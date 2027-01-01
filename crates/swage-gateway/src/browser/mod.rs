//! Gateway-owned browser host for the semantic browser tools.
//!
//! The browser is deliberately hosted here, not in agent sandboxes. Agents see
//! only stable refs from the accessibility snapshot; CDP ids stay inside this
//! module as implementation detail.

mod devtools_pipe;
pub(crate) mod lifecycle;
mod message_box;
mod own_address;
pub(crate) mod person;
mod render;
mod session_pages;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chromiumoxide::cdp::browser_protocol::accessibility::{
    AxNode, EnableParams, GetFullAxTreeParams, QueryAxTreeParams,
};
use chromiumoxide::cdp::browser_protocol::dom::{
    BackendNodeId, DescribeNodeParams, GetDocumentParams, QuerySelectorParams, ResolveNodeParams,
};
use chromiumoxide::cdp::browser_protocol::fetch::{
    ContinueRequestParams, EnableParams as FetchEnableParams, EventRequestPaused,
    FailRequestParams, RequestPattern, RequestStage,
};
use chromiumoxide::cdp::browser_protocol::network::{ErrorReason, LoaderId, ResourceType};
use chromiumoxide::cdp::browser_protocol::page::{
    CaptureScreenshotFormat, CaptureScreenshotParams, EventFrameDetached, EventFrameNavigated,
    EventNavigatedWithinDocument, FrameDetachedReason, FrameId, FrameTree, GetFrameTreeParams,
    NavigateParams, SetLifecycleEventsEnabledParams,
};
use chromiumoxide::cdp::browser_protocol::target::{CloseTargetParams, TargetId};
use chromiumoxide::cdp::js_protocol::runtime::{CallArgument, CallFunctionOnParams};
use chromiumoxide::error::CdpError;
use chromiumoxide::listeners::EventStream;
use chromiumoxide::{Browser, Page};
use futures::{FutureExt, StreamExt};
use reqwest::Url;
use serde::Deserialize;
use serde_json::json;
use swage_core::ToolError;
use swage_core::program::find_program;
use swage_core::secret_masking::{
    REDACTED_SECRET, RecordMask, RegisteredSecretValues, mask_record_text,
    mask_record_text_with_reason,
};
use swage_plugin::{Held, ProcessKeeper};
use swage_protocol::client::browser_page::{BrowserPageDialog, BrowserPageDialogKind};
use swage_protocol::client::resource::{Resource, site_host};
use swage_protocol::plugin::PluginProcessStopReason;
use swage_sandbox::{ChildProcessManager, cleanup_failed_startup_process};
use swage_tool::session_policy::TurnCallPolicy;
use tokio::sync::{Mutex, RwLock};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use tracing::{debug, warn};

pub use lifecycle::{BrowserConfig, BrowserTurn};
use message_box::{BoxPart, ListenedPages, MessageBox, MessageBoxes, ToldBox};
pub(crate) use own_address::OwnPort;
pub use render::{RefEntry, RefTable, RenderedSnapshot, render_snapshot};
use render::{element_reference, parse_reference_snapshot, prepare_snapshot, tail_truncate};
use session_pages::SessionPages;

use crate::tool::browser::{message_box_definition, result_definition};

const DEFAULT_PROFILE: &str = "default";
const LOAD_SETTLE: Duration = Duration::from_secs(1);
/// How long a navigation let go on after a late site approval has to load.
const APPROVED_NAVIGATION_LOAD_TIMEOUT: Duration = Duration::from_secs(10);
/// The one Chromium is the install's, shared by every session's pages.
const INSTALL_SCOPE: &str = "install";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserActionKind {
    Read,
    Action,
}

#[derive(Clone)]
pub struct BrowserObservation {
    pub output: String,
    pub url: String,
    pub title: String,
    pub snapshot_seq: u64,
    /// Whether private input prevents pictures until the page closes.
    pub pictures_withheld: bool,
    pub full_snapshot: Option<String>,
    pub refs: RefTable,
    pub(crate) registered_values: Arc<Vec<String>>,
    /// The message box shown in place of the page, without its secrets.
    pub(crate) message_box: Option<BrowserPageDialog>,
}

impl std::fmt::Debug for BrowserObservation {
    fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fmt.debug_struct("BrowserObservation")
            .field("url", &self.url)
            .field("title", &self.title)
            .field("snapshot_seq", &self.snapshot_seq)
            .finish_non_exhaustive()
    }
}

/// A document request of the page, or of a frame in it, held before it is
/// sent while the running call decides its site. Answering lets that very request go on —
/// a form's POST with its body included — or fails it; a request dropped
/// unanswered fails as cancelled.
#[derive(Debug)]
pub struct SiteRequest {
    pub url: String,
    pub host: String,
    pub(crate) reported_url: String,
    pub(crate) reported_host: String,
    reply: tokio::sync::oneshot::Sender<SiteAnswer>,
}

#[derive(Debug, PartialEq)]
pub(crate) enum SiteAnswer {
    Go,
    Refused(String),
    /// The person was asked and said no.
    Declined,
    Unanswered,
    Waiting(String),
}

impl SiteRequest {
    /// Let the held request go on (`Ok`), or fail it with the reason.
    pub fn answer(self, outcome: Result<(), String>) {
        let _ = self.reply.send(match outcome {
            Ok(()) => SiteAnswer::Go,
            Err(reason) => SiteAnswer::Refused(reason),
        });
    }

    /// Fail the held request because the person said no to its site.
    pub fn declined(self) {
        let _ = self.reply.send(SiteAnswer::Declined);
    }

    /// Fail the held request because the question about its site ran out
    /// of time with nobody answering it.
    pub fn unanswered(self) {
        let _ = self.reply.send(SiteAnswer::Unanswered);
    }

    /// Fail the held request because the question about its site waits for the
    /// person, who has not answered it.
    pub fn left_waiting(self, told: String) {
        let _ = self.reply.send(SiteAnswer::Waiting(told));
    }

    /// A held request for `url`, and how it is answered.
    #[cfg(test)]
    pub(crate) fn for_tests(
        url: &str,
        host: &str,
    ) -> (Self, tokio::sync::oneshot::Receiver<SiteAnswer>) {
        let (reply, answered) = tokio::sync::oneshot::channel();
        (
            Self {
                url: url.into(),
                host: host.into(),
                reported_url: url.into(),
                reported_host: host.into(),
                reply,
            },
            answered,
        )
    }
}

/// Who decides the sites a session's page may open.
enum SiteAuthority {
    /// No site policy applies: every destination the address checks pass
    /// opens.
    Open,
    /// The hosts decided so far, the call policy that decided them and,
    /// while a call runs, where to ask about another. With no call running,
    /// an undecided host is refused.
    Decided {
        hosts: HashSet<String>,
        /// A pending hop can cache its answer while this decision set is current.
        generation: Arc<()>,
        policy: TurnCallPolicy,
        asker: Option<tokio::sync::mpsc::UnboundedSender<SiteRequest>>,
        /// The sites that wait for the person's yes, which no setting opens.
        waiting: Vec<Resource>,
    },
}

type SiteAuthorities = std::sync::Mutex<HashMap<String, SiteAuthority>>;

/// Site handling for one browser command, installed when it owns the page.
pub(crate) enum SiteDecisions {
    Keep,
    Open,
    Ask {
        asker: tokio::sync::mpsc::UnboundedSender<SiteRequest>,
        fresh: bool,
        policy: TurnCallPolicy,
        /// The sites that wait for the person's yes in the call's run.
        waiting: Vec<Resource>,
    },
}

/// While held, the session's page asks its call about each site not yet
/// decided; dropping it ends the asking, and the decided hosts remain.
pub struct SiteHold {
    authorities: Arc<SiteAuthorities>,
    session_id: String,
    asker: tokio::sync::mpsc::UnboundedSender<SiteRequest>,
    /// The hosts decided before a `fresh` hold, under the same call policy,
    /// that it decides again.
    set_aside: HashSet<String>,
    /// A set-aside host kept decided because the page shows it.
    kept: Option<String>,
}

impl SiteHold {
    /// Keep `host` decided while this hold runs, where it was decided before
    /// the hold set it aside: a navigation refused or given up leaves the
    /// page on that host, which is still allowed the site it was opened on.
    fn keep(&mut self, host: &str) {
        if !self.set_aside.contains(host) {
            return;
        }
        if let Some(SiteAuthority::Decided { hosts, asker, .. }) = self
            .authorities
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&self.session_id)
            && asker
                .as_ref()
                .is_some_and(|current| current.same_channel(&self.asker))
        {
            hosts.insert(host.to_string());
            self.kept = Some(host.to_string());
        }
    }

    /// The page has left the kept host for `landed`: decide the kept host
    /// again, as the fresh hold would have, unless the page landed on it.
    fn left_kept(&mut self, landed: Option<&str>) {
        let Some(kept) = self.kept.take() else {
            return;
        };
        if landed == Some(kept.as_str()) {
            return;
        }
        if let Some(SiteAuthority::Decided { hosts, .. }) = self
            .authorities
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&self.session_id)
        {
            hosts.remove(&kept);
        }
    }
}

impl Drop for SiteHold {
    fn drop(&mut self) {
        if let Some(SiteAuthority::Decided { asker, .. }) = self
            .authorities
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&self.session_id)
            && asker
                .as_ref()
                .is_some_and(|current| current.same_channel(&self.asker))
        {
            *asker = None;
        }
    }
}

/// A page's held navigations: those refused and not yet told, how many are
/// waiting on a decision, and how many have been let go on after one.
#[derive(Debug, Default)]
struct SiteGate {
    configured: Vec<String>,
    /// Refused navigations not yet told, each with the call it belongs to.
    /// A call's own refusal fails it; any other is told as a note with the
    /// next thing the browser returns.
    stopped: Vec<StoppedNavigation>,
    /// How many calls have acted on the page, numbering each.
    calls: u64,
    /// The navigation or action running on the page, whose document
    /// requests are its own.
    running: Option<u64>,
    /// A `browser_navigate` ended before its navigation did, as when the
    /// turn that ran it was stopped or ran out of time: the browser library
    /// still waits on that navigation and holds the page's next one behind
    /// it until the next call releases it.
    unfinished_navigation: bool,
    /// The person has the page: they open what they choose, and only the
    /// gateway's own address stays shut to it.
    with_person: bool,
    /// The document a running action acts on. While one runs, child-frame
    /// document requests meet the same site checks as top-level ones, so a
    /// form posting into a frame cannot reach a site the session has not
    /// allowed.
    acting: Option<LoaderId>,
    held: usize,
    released: u64,
    /// What was typed on the page that no agent may see: registered secrets,
    /// and passwords and codes the person typed. Kept for the page's
    /// lifetime, including after rotation.
    typed_secrets: Vec<String>,
    /// Whether one of those is a registered secret the agent had entered.
    entered_secret: bool,
    /// Woken when a refusal is recorded in `stopped`. A request failed as
    /// aborted keeps the page's document, so a navigation command waiting
    /// for a new one would wait out its deadline; this ends the wait.
    refused: Arc<tokio::sync::Notify>,
}

/// How many refused navigations a page keeps untold. A page that retries a
/// refused navigation, or tries one site after another, would otherwise
/// grow the list, and the next tool result with it, until a call drains it.
const UNTOLD_REFUSALS: usize = 4;

impl SiteGate {
    /// Keep `stopped` to be told, once for each call and host, a frame's
    /// apart from the page's own. Past
    /// `UNTOLD_REFUSALS` the newest is dropped. The running call's own
    /// first refusal has an extra slot so it cannot displace an earlier note.
    fn record_refusal(&mut self, stopped: StoppedNavigation) {
        if self.stopped.iter().any(|kept| {
            kept.call == stopped.call
                && kept.host == stopped.host
                && kept.frame == stopped.frame
                && kept.opened_by_call == stopped.opened_by_call
        }) {
            return;
        }
        if self.stopped.len() >= UNTOLD_REFUSALS
            && !stopped.call.is_some_and(|call| {
                self.running == Some(call) && stopped.fails(call) && !self.has_refusal(call)
            })
        {
            return;
        }
        self.stopped.push(stopped);
    }

    fn has_refusal(&self, call: u64) -> bool {
        self.stopped.iter().any(|stopped| stopped.fails(call))
    }

    /// The first refusal belonging to `call`. Other calls' refusals
    /// stay available for the next observation.
    fn take_refusal(&mut self, call: Option<u64>) -> Option<StoppedNavigation> {
        let call = call?;
        let first = self
            .stopped
            .iter()
            .position(|stopped| stopped.fails(call))?;
        let own = self.stopped.remove(first);
        self.stopped.retain(|stopped| !stopped.fails(call));
        Some(own)
    }
}

#[derive(Debug, Clone)]
struct StoppedNavigation {
    url: String,
    host: String,
    refusal: SiteRefusal,
    /// Whether a frame inside the page asked for it, not the page itself.
    frame: bool,
    /// Whether the frame was part of a page `call` opened, which is no
    /// failure of the call.
    opened_by_call: bool,
    /// The call running when the page asked for it; `None` where none was.
    call: Option<u64>,
}

#[derive(Debug, Clone)]
enum SiteRefusal {
    /// No call was running to ask about the site.
    NoDecision,
    /// The call asking about the site ended before it was answered.
    Cancelled,
    /// The question about the site ran out of time unanswered.
    Unanswered,
    /// The question about the site waits for the person, as the reason says.
    Waiting(String),
    /// The person was asked about the site and said no.
    Declined,
    Rejected(String),
}

impl StoppedNavigation {
    fn fails(&self, call: u64) -> bool {
        self.call == Some(call) && !self.opened_by_call
    }

    /// The error of the call this refusal fails, saying where it left the
    /// page.
    fn into_error(self, tool: &str, place: PagePlace, secrets: &[String]) -> ToolError {
        let place = match place {
            PagePlace::Stayed => "the page stayed where it was".to_owned(),
            PagePlace::MovedTo(url) => format!("the page is now at {url}"),
            PagePlace::Unknown => "the page's address could not be read".to_owned(),
        };
        let host = self.host;
        let waits = matches!(self.refusal, SiteRefusal::Waiting(_));
        let declined = matches!(self.refusal, SiteRefusal::Declined);
        let mut message = match (self.refusal, self.frame) {
            (SiteRefusal::Rejected(reason) | SiteRefusal::Waiting(reason), false) => {
                format!("{reason}; {place}")
            }
            (SiteRefusal::Rejected(reason) | SiteRefusal::Waiting(reason), true) => {
                format!("a frame in the page could not open {host}: {reason}; {place}")
            }
            (SiteRefusal::Declined, false) => format!(
                "The person was asked whether the browser may open {host} and said no; {place}"
            ),
            (SiteRefusal::Declined, true) => format!(
                "The person was asked whether a frame in the page may open {host} and said no; \
                 {place}"
            ),
            (SiteRefusal::Cancelled, false) => format!("the navigation to {host} was cancelled"),
            (SiteRefusal::Cancelled, true) => {
                format!("a frame in the page could not open {host}: the navigation was cancelled")
            }
            (SiteRefusal::Unanswered, false) => {
                format!("nobody answered whether the browser may open {host}; {place}")
            }
            (SiteRefusal::Unanswered, true) => {
                format!("nobody answered whether a frame in the page may open {host}; {place}")
            }
            (SiteRefusal::NoDecision, false) => format!(
                "the page tried to go on to {host}, which this session has not allowed; {place}"
            ),
            (SiteRefusal::NoDecision, true) => format!(
                "a frame in the page tried to open {host}, which this session has not allowed; {place}"
            ),
        };
        mask_record_text(&mut message, secrets);
        let name = tool.to_string();
        if waits {
            // The action that led to the site may have done its own part.
            ToolError::ExecutionUncertain {
                source: Box::new(ToolError::WaitsForYes {
                    name,
                    told: message,
                }),
            }
        } else {
            let message = short_detail(&message);
            if declined {
                ToolError::Declined {
                    name,
                    told: message,
                }
            } else {
                ToolError::ExecutionFailed { name, message }
            }
        }
    }

    /// How a refusal no call was failed with is told beside what the
    /// browser returns next.
    fn note(mut self, secrets: &[String]) -> String {
        let url_mask = mask_record_text_with_reason(&mut self.url, secrets);
        let withheld = if url_mask == RecordMask::Secret {
            "The address contains a secret, so it is withheld."
        } else {
            "The address is withheld."
        };
        let host_masked = mask_record_text(&mut self.host, secrets);
        // A note offers the model only an address it can open as written:
        // masked text names no destination, and opening it would send the
        // page somewhere the note never meant.
        let nameable = if host_masked {
            Nameable::Nothing
        } else if url_mask != RecordMask::Unchanged {
            Nameable::Site
        } else {
            Nameable::Address
        };
        if self.frame {
            let host = self.host;
            return match self.refusal {
                SiteRefusal::Rejected(mut reason) | SiteRefusal::Waiting(mut reason) => {
                    mask_record_text(&mut reason, secrets);
                    format!(
                        "A frame in the page tried to open {host} and was stopped: {reason}\n\n"
                    )
                }
                SiteRefusal::Declined => format!(
                    "A frame in the page tried to open {host} and was stopped: the person was asked whether it might and said no. Do not open {host} another way unless they tell you to.\n\n"
                ),
                SiteRefusal::Cancelled => format!(
                    "A frame in the page tried to open {host} and was stopped: the navigation was cancelled.\n\n"
                ),
                SiteRefusal::Unanswered => format!(
                    "A frame in the page tried to open {host} and was stopped: nobody answered whether it might.\n\n"
                ),
                SiteRefusal::NoDecision => format!(
                    "A frame in the page tried to open {host} and was stopped: this session has not allowed that site.\n\n"
                ),
            };
        }
        match self.refusal {
            SiteRefusal::Rejected(mut reason) | SiteRefusal::Waiting(mut reason) => {
                mask_record_text(&mut reason, secrets);
                format!(
                    "The page tried to go on to {} and stayed here: {reason}\n\n",
                    self.host
                )
            }
            SiteRefusal::Declined => format!(
                "The page tried to go on to {host}, the person was asked whether it might and said no, and it stayed here. Do not open {host} another way unless they tell you to.\n\n",
                host = self.host
            ),
            SiteRefusal::Cancelled => {
                format!("The navigation to {} was cancelled.\n\n", self.host)
            }
            SiteRefusal::Unanswered => match nameable {
                Nameable::Address => format!(
                    "The page tried to go on to {}, nobody answered whether it might, and it stayed here; open {} with browser_navigate to ask again.\n\n",
                    self.host, self.url
                ),
                Nameable::Site => format!(
                    "The page tried to go on to {host}, nobody answered whether it might, and it stayed here. {withheld} To ask again whether the browser may open {host}, open a page on it with browser_navigate.\n\n",
                    host = self.host
                ),
                Nameable::Nothing => format!(
                    "The page tried to go on to a site, nobody answered whether it might, and it stayed here. {withheld}\n\n"
                ),
            },
            SiteRefusal::NoDecision => match nameable {
                Nameable::Address => format!(
                    "The page tried to go on to {} after the last action had finished, and stayed here; open {} with browser_navigate to ask.\n\n",
                    self.host, self.url
                ),
                Nameable::Site => format!(
                    "The page tried to go on to {host} after the last action had finished, and stayed here. {withheld} To ask whether the browser may open {host}, open a page on it with browser_navigate.\n\n",
                    host = self.host
                ),
                Nameable::Nothing => format!(
                    "After the last action had finished, the page tried to go on to a site this session has not allowed, and stayed here. {withheld}\n\n"
                ),
            },
        }
    }
}

/// Where a call has left the page.
enum PagePlace {
    Stayed,
    MovedTo(String),
    Unknown,
}

/// How much of a stopped navigation's destination its note can name once
/// secrets are masked.
enum Nameable {
    /// Nothing was masked: the address is given as the one to open.
    Address,
    /// The address holds a secret and the host does not: the host is named
    /// as the site to ask about, and the address is left out.
    Site,
    /// The host holds a secret: neither is named, and nothing is offered to
    /// open.
    Nothing,
}

/// A site question can outlive the future that awaits its answer.
struct HeldSiteQuestion(Arc<std::sync::Mutex<SiteGate>>);

impl HeldSiteQuestion {
    fn begin(gate: &Arc<std::sync::Mutex<SiteGate>>) -> Self {
        gate.lock().unwrap_or_else(|e| e.into_inner()).held += 1;
        Self(Arc::clone(gate))
    }
}

impl Drop for HeldSiteQuestion {
    fn drop(&mut self) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).held -= 1;
    }
}

/// A navigation or an action running on the page, numbered so that the
/// requests it starts, and their refusals, are told as its own. An action
/// also keeps child-frame document requests under the site checks. Ends
/// when the call finishes or is cancelled.
struct CallOnPage {
    gate: Arc<std::sync::Mutex<SiteGate>>,
    call: u64,
}

impl CallOnPage {
    /// `acting` is the document an action acts on; `None` for a navigation.
    fn begin(gate: &Arc<std::sync::Mutex<SiteGate>>, acting: Option<LoaderId>) -> Self {
        let mut locked = gate.lock().unwrap_or_else(|e| e.into_inner());
        locked.calls += 1;
        locked.running = Some(locked.calls);
        locked.acting = acting;
        Self {
            gate: Arc::clone(gate),
            call: locked.calls,
        }
    }
}

impl Drop for CallOnPage {
    fn drop(&mut self) {
        let mut gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        if gate.running == Some(self.call) {
            gate.running = None;
            gate.acting = None;
            gate.stopped.truncate(UNTOLD_REFUSALS);
        }
    }
}

/// A task holding document requests, ended with the page or the browser it
/// watches.
struct SiteWatch(JoinHandle<()>);

impl Drop for SiteWatch {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Debug, Clone)]
pub struct BrowserActionAudit {
    pub url_before: Option<String>,
    pub url_after: String,
    pub title_after: String,
    pub target: Option<RefEntry>,
    pub navigated: bool,
    /// Present after answering a box in a separate window.
    pub answered_window_open: Option<bool>,
    pub(crate) screenshot: Option<CapturedScreenshot>,
}

#[derive(Clone)]
pub(crate) struct CapturedScreenshot {
    pub bytes: Vec<u8>,
    pub registered_values: Arc<Vec<String>>,
}

impl std::fmt::Debug for CapturedScreenshot {
    fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fmt.debug_struct("CapturedScreenshot")
            .field("size", &self.bytes.len())
            .finish_non_exhaustive()
    }
}

/// What the call established while it held the page. A dropped reply can
/// leave Chromium's execution unknown even after dispatch began.
#[derive(Default)]
pub(crate) struct BrowserActionReceipt {
    pub started: bool,
    pub acknowledged: bool,
    pub url_before: Option<String>,
    pub url_requested: Option<String>,
    pub target: Option<RefEntry>,
    pub url_after: Option<String>,
    pub title_after: Option<String>,
    pub navigated: Option<bool>,
    pub answered_window_open: Option<bool>,
    pub pictures_withheld: bool,
    /// The message box the call left the page showing.
    pub message_box: Option<BrowserPageDialog>,
}

impl BrowserActionReceipt {
    fn start(
        &mut self,
        before: Option<&str>,
        target: Option<&RefEntry>,
        secrets: &[String],
        pictures_withheld: bool,
    ) {
        self.pictures_withheld = pictures_withheld;
        self.started = true;
        self.url_before = before.map(str::to_owned);
        if let Some(url) = &mut self.url_before {
            mask_record_text(url, secrets);
        }
        self.target = target.cloned();
        if let Some(target) = &mut self.target {
            mask_ref(target, secrets);
        }
    }

    fn request_url(&mut self, url: &str, secrets: &[String]) {
        let mut url = url.to_owned();
        mask_record_text(&mut url, secrets);
        self.url_requested = Some(url);
    }

    fn observe_url(&mut self, mut url: String, navigated: Option<bool>, secrets: &[String]) {
        mask_record_text(&mut url, secrets);
        self.url_after = Some(url);
        self.note_navigation(navigated);
    }

    fn note_navigation(&mut self, navigated: Option<bool>) {
        self.navigated = self.navigated.filter(|observed| *observed).or(navigated);
    }

    fn observe(&mut self, observation: &BrowserObservation) {
        self.url_after = Some(observation.url.clone());
        self.title_after = Some(observation.title.clone());
        self.message_box.clone_from(&observation.message_box);
        self.pictures_withheld = observation.pictures_withheld;
    }
}

/// A document committed while an input was in flight is evidence even
/// when Chromium's command reply or the later snapshot is never read.
struct ActionNavigation<'a> {
    events: Option<EventStream<EventFrameNavigated>>,
    receipt: &'a mut BrowserActionReceipt,
    sites: Arc<std::sync::Mutex<SiteGate>>,
    registered: &'a RegisteredSecretValues,
}

impl ActionNavigation<'_> {
    fn observe_commits(&mut self) {
        let Some(events) = self.events.as_mut() else {
            return;
        };
        let mut committed = None;
        while let Some(Some(event)) = events.next().now_or_never() {
            if event.frame.parent_id.is_none() {
                committed = Some(event);
            }
        }
        if let Some(event) = committed {
            // A finished snapshot owns its observed URL and title. A
            // pending snapshot can still keep the latest committed URL.
            self.receipt.navigated = Some(true);
            if self.receipt.title_after.is_none() {
                let url =
                    event.frame.url.clone() + event.frame.url_fragment.as_deref().unwrap_or("");
                self.receipt.observe_url(
                    url,
                    Some(true),
                    &combined_secrets(&self.sites, &self.registered.current()),
                );
            }
        }
    }
}

impl Drop for ActionNavigation<'_> {
    fn drop(&mut self) {
        self.observe_commits();
    }
}

pub struct BrowserHost {
    config: BrowserConfig,
    lifecycle: Mutex<BrowserState>,
    /// Each session's site authority, read by its page's navigation watch.
    sites: Arc<SiteAuthorities>,
    registered_secrets: RegisteredSecretValues,
    /// The gateway's port, which every page is refused on this machine.
    own_port: OwnPort,
    /// The pages the person is using themselves.
    with_person: Mutex<person::PersonPages>,
    /// The hosts whose pages the person handed to each session's agent, which
    /// are among what they allowed that session
    /// ([`crate::question::SessionAnswers::load`]).
    given_sites: std::sync::Mutex<HashMap<String, HashSet<String>>>,
}

/// Process selection and page reservation change together under this lock.
/// A browser action carries its reservation outside the lock.
struct BrowserState {
    sessions: SessionPages,
    processes: ProcessKeeper<BrowserProcess>,
}

struct BrowserProcess {
    closed: CancellationToken,
    pid: u32,
    child: Mutex<ChildProcessManager>,
    /// Written only to close it, so no command waits on another's answer.
    browser: Arc<RwLock<Browser>>,
    handler: std::sync::Mutex<Option<JoinHandle<()>>>,
    watched_pages: WatchedPages,
    listened_pages: ListenedPages,
    /// Held only so that the watch ends with the process.
    _frame_watch: SiteWatch,
    _windows: AbortOnDropHandle<()>,
}

#[async_trait]
impl Held for BrowserProcess {
    async fn stop(&self, reason: PluginProcessStopReason) {
        // One that ended by itself answers nothing.
        if !self.closed.is_cancelled() {
            self.closed.cancel();
            if let Err(error) = self.browser.write().await.close().await {
                debug!(%error, ?reason, "browser CDP close failed");
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        self.reap().await;
    }
}

impl BrowserProcess {
    /// Close a page whatever it would say to being left, which would
    /// otherwise wait for an answer nobody gives.
    async fn close_page(&self, page: TargetId) -> Result<(), CdpError> {
        self.browser
            .read()
            .await
            .execute(CloseTargetParams::new(page))
            .await
            .map(drop)
    }

    async fn reap(&self) {
        if let Some(handler) = self
            .handler
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            handler.abort();
        }
        if let Err(error) = self
            .child
            .lock()
            .await
            .graceful_shutdown(Duration::from_secs(2))
            .await
        {
            warn!(%error, "browser process did not shut down cleanly");
        }
    }
}

struct PageSession {
    /// Stable while the page passes between agent and person, never
    /// inherited by a new page in the same conversation.
    id: uuid::Uuid,
    page: Page,
    /// The sites the page's own navigations may reach; shared with the
    /// task that holds each top-level request until it is decided.
    sites: Arc<std::sync::Mutex<SiteGate>>,
    /// Held only so that the watch ends with the page.
    _site_watch: SiteWatch,
    /// The gate's `released` count when the page was last settled.
    released_seen: u64,
    refs: RefTable,
    masked_backend_nodes: HashSet<BackendNodeId>,
    masked_selectors: HashSet<String>,
    /// Fields that are masked under one name of theirs only: a message box
    /// opened before the page had told the other.
    half_masked: Vec<RefEntry>,
    /// Fields that hold a password or a code the person typed. No picture is
    /// taken of the page while one is on it.
    kept_fields: HashSet<BackendNodeId>,
    /// What the person hid, including in fields the site restores later.
    hidden: Option<person::HiddenOnDocument>,
    /// No picture is taken for as long as the page is open: something the
    /// person hid could be in one unnoticed.
    no_pictures: bool,
    snapshot_seq: u64,
    /// The message boxes the page opens, whoever is using it.
    boxes: Arc<MessageBoxes>,
    /// Each open box keeps its own draft when another window interrupts.
    told_boxes: HashMap<u32, ToldBox>,
}

impl BrowserHost {
    pub fn new(config: BrowserConfig) -> Arc<Self> {
        Self::for_gateway(
            config,
            RegisteredSecretValues::default(),
            OwnPort::default(),
        )
    }

    fn for_gateway(
        config: BrowserConfig,
        registered_secrets: RegisteredSecretValues,
        own_port: OwnPort,
    ) -> Arc<Self> {
        let process_idle = config.process_idle;
        Arc::new(Self {
            config,
            lifecycle: Mutex::new(BrowserState {
                sessions: SessionPages::default(),
                processes: ProcessKeeper::new(process_idle),
            }),
            sites: Arc::new(std::sync::Mutex::new(HashMap::new())),
            registered_secrets,
            own_port,
            with_person: Mutex::default(),
            given_sites: std::sync::Mutex::default(),
        })
    }

    pub async fn shutdown(&self) {
        let mut state = self.lifecycle.lock().await;
        state.sessions = SessionPages::default();
        state
            .processes
            .stop_all(PluginProcessStopReason::GatewayStopping)
            .await;
    }

    #[doc(hidden)]
    pub async fn browser_pid_for_tests(&self) -> Option<u32> {
        self.lifecycle
            .lock()
            .await
            .processes
            .current(INSTALL_SCOPE)
            .await
            .map(|process| process.pid)
    }

    /// Drop pages nobody has used for `page_idle`; with no page left, a
    /// Chromium unused for `process_idle` stops.
    pub async fn sweep_idle(&self) {
        let now = Instant::now();
        let (expired, process) = {
            let mut state = self.lifecycle.lock().await;
            let process = state.processes.current(INSTALL_SCOPE).await;
            let expired = state.sessions.take_idle(now);
            if state.sessions.is_empty() {
                state.processes.sweep_idle(now).await;
            }
            (expired, process)
        };
        let Some(process) = process else {
            return;
        };
        for session in expired {
            for target in process.listened_pages.targets(&session.boxes) {
                if let Err(error) = process.close_page(target).await {
                    debug!(%error, "failed to close an expired browser page or window");
                }
            }
        }
    }
}

impl BrowserState {
    /// Forget a Chromium that ended by itself, so the next use starts one.
    /// The pages that went with it stay on record until their sessions have
    /// been told ([`SessionPages::existing`]).
    async fn forget_ended(&mut self) {
        let Some(process) = self.processes.current(INSTALL_SCOPE).await else {
            return;
        };
        if process.closed.is_cancelled() || !process.child.lock().await.is_running() {
            warn!(
                pid = process.pid,
                "the agents' browser had stopped by itself"
            );
            process.closed.cancel();
            process.reap().await;
            self.processes.forget(INSTALL_SCOPE, &process).await;
        }
    }

    /// The install's Chromium, started on first use.
    async fn ensure_process(
        &mut self,
        config: &BrowserConfig,
        own_port: &OwnPort,
    ) -> Result<Arc<BrowserProcess>, ToolError> {
        self
            .processes
            .get_or_start(INSTALL_SCOPE, || async {
                match spawn_browser(config, own_port, false).await {
                    Ok(process) => Ok(process),
                    Err(sandboxed_error) => {
                        warn!(error = %sandboxed_error, "sandboxed Chromium launch failed; retrying with --no-sandbox");
                        spawn_browser(config, own_port, true).await.map_err(|error| match error {
                            ToolError::ExecutionFailed { name, message } => ToolError::ExecutionFailed {
                                name,
                                message: format!("{message}; retry after the previous browser exits, or restart the gateway"),
                            },
                            error => error,
                        })
                    }
                }
            }, || ToolError::ExecutionFailed {
                name: "browser".to_string(),
                message: "the gateway is stopping; no browser starts now".to_string(),
            })
            .await
    }
}

impl BrowserHost {
    /// Decide each site `session_id`'s page goes on to by asking `asker`,
    /// until the returned hold is dropped. Each top-level request to a host
    /// neither configured nor decided waits, unsent, for the answer. Hosts
    /// decided before are kept only for a hold that is not `fresh` and runs
    /// under the same call `policy` that decided them, so a changed preset
    /// or attendance decides every site again.
    pub fn hold_sites(
        &self,
        session_id: &str,
        asker: tokio::sync::mpsc::UnboundedSender<SiteRequest>,
        fresh: bool,
        policy: TurnCallPolicy,
    ) -> SiteHold {
        let mut authorities = self.sites.lock().unwrap_or_else(|e| e.into_inner());
        let (hosts, set_aside) = match authorities.remove(session_id) {
            Some(SiteAuthority::Decided {
                hosts,
                policy: decided_under,
                ..
            }) if decided_under == policy => {
                if fresh {
                    (HashSet::new(), hosts)
                } else {
                    (hosts, HashSet::new())
                }
            }
            _ => (HashSet::new(), HashSet::new()),
        };
        authorities.insert(
            session_id.to_string(),
            SiteAuthority::Decided {
                hosts,
                generation: Arc::new(()),
                policy,
                asker: Some(asker.clone()),
                waiting: Vec::new(),
            },
        );
        SiteHold {
            authorities: Arc::clone(&self.sites),
            session_id: session_id.to_string(),
            asker,
            set_aside,
            kept: None,
        }
    }

    /// Forget the sites decided for `session_id`'s page, as when its preset
    /// changes: until a call decides them again, its page opens only the
    /// configured hosts.
    pub fn forget_sites(&self, session_id: &str) {
        if let Some(SiteAuthority::Decided {
            hosts, generation, ..
        }) = self
            .sites
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(session_id)
        {
            hosts.clear();
            *generation = Arc::new(());
        }
    }

    /// The person handed `session_id`'s agent a page on `host`, which allows
    /// that session the host, whatever its preset would decide, until the
    /// person forgets their answer about it.
    pub(crate) fn give_site(&self, session_id: &str, host: String) {
        self.given_sites
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(session_id.to_owned())
            .or_default()
            .insert(host);
    }

    /// The hosts whose pages the person handed to `session_id`'s agent.
    pub(crate) fn given_sites(&self, session_id: &str) -> Vec<String> {
        self.given_sites
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .map(|hosts| hosts.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Reconsider, in every session, each site among `listed`, which wait
    /// for the person's yes from now on.
    pub(crate) fn forget_sites_among(&self, listed: &[Resource]) {
        let forgotten = |host: &str| {
            let site = Resource::site(host);
            listed.iter().any(|thing| thing.covers(&site))
        };
        for given in (self.given_sites.lock())
            .unwrap_or_else(|e| e.into_inner())
            .values_mut()
        {
            given.retain(|host| !forgotten(host));
        }
        for authority in (self.sites.lock())
            .unwrap_or_else(|e| e.into_inner())
            .values_mut()
        {
            if let SiteAuthority::Decided {
                hosts,
                generation,
                waiting,
                ..
            } = authority
            {
                waiting.extend_from_slice(listed);
                hosts.retain(|host| !forgotten(host));
                *generation = Arc::new(());
            }
        }
    }

    /// Reconsider a forgotten host in the affected sessions on their next hop.
    pub(crate) fn forget_site(&self, host: &str, session_id: Option<&str>) {
        for (session, given) in self
            .given_sites
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter_mut()
        {
            if session_id.is_none_or(|id| session == id) {
                given.remove(host);
            }
        }
        let mut authorities = self.sites.lock().unwrap_or_else(|e| e.into_inner());
        for (session, authority) in authorities.iter_mut() {
            if session_id.is_none_or(|id| session == id)
                && let SiteAuthority::Decided {
                    hosts, generation, ..
                } = authority
            {
                hosts.remove(host);
                *generation = Arc::new(());
            }
        }
    }

    /// Let `session_id`'s page open every destination the address checks
    /// pass, as where no site policy applies.
    pub fn open_sites(&self, session_id: &str) {
        self.sites
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session_id.to_string(), SiteAuthority::Open);
    }

    fn install_site_decisions(&self, session_id: &str, sites: SiteDecisions) -> Option<SiteHold> {
        match sites {
            SiteDecisions::Keep => None,
            SiteDecisions::Open => {
                self.open_sites(session_id);
                None
            }
            SiteDecisions::Ask {
                asker,
                fresh,
                policy,
                waiting,
            } => {
                let hold = self.hold_sites(session_id, asker, fresh, policy);
                if let Some(SiteAuthority::Decided { waiting: kept, .. }) = (self.sites.lock())
                    .unwrap_or_else(|e| e.into_inner())
                    .get_mut(session_id)
                {
                    *kept = waiting;
                }
                Some(hold)
            }
        }
    }
}

impl BrowserTurn {
    /// Run a non-navigation action on the session's existing page. The
    /// page's current document meets the site policy in force first, so a
    /// site forgotten or a policy tightened since it loaded is decided again
    /// before anything reads or acts on it.
    async fn with_existing_page<R>(
        &self,
        sites: SiteDecisions,
        tool: &str,
        kind: BrowserActionKind,
        action: impl AsyncFnOnce(&mut PageSession) -> Result<R, ToolError>,
    ) -> Result<Option<R>, ToolError> {
        let reservation = self
            .host
            .lifecycle
            .lock()
            .await
            .sessions
            .existing(&self.session_id)?;
        let Some(reservation) = reservation else {
            return Ok(None);
        };
        reservation
            .run(self.page_idle, async |slot| match slot.as_mut() {
                Some(page) => {
                    page.release_unfinished_navigation().await;
                    self.refresh_site_settings(page);
                    let _hold = self.install_site_decisions(sites);
                    let url = current_url(&page.page).await?;
                    if let Some(stopped) = self.site_hop(page).decide(&url).await {
                        page.refs.clear();
                        let error = if let Some(open) = page.boxes.now() {
                            self.refuse_box(page, &open, tool, stopped)
                        } else {
                            stopped.into_error(tool, PagePlace::Stayed, &self.page_secrets(page))
                        };
                        return Err(error.before_execution());
                    }
                    let _call = match kind {
                        BrowserActionKind::Action => {
                            let document = match page.boxes.now() {
                                // The page can tell nothing until its box is
                                // answered.
                                Some(open) => open.document.clone().unwrap_or_default(),
                                None => {
                                    page.boxes
                                        .unless_open(
                                            page.page.execute(GetFrameTreeParams::default()),
                                        )
                                        .await
                                        .ok_or_else(|| self.answer_first(tool, page))?
                                        .map_err(browser_error(
                                            tool,
                                            "failed to read the page's frames",
                                        ))
                                        .map_err(ToolError::before_execution)?
                                        .result
                                        .frame_tree
                                        .frame
                                        .loader_id
                                }
                            };
                            Some(CallOnPage::begin(&page.sites, Some(document)))
                        }
                        BrowserActionKind::Read => None,
                    };
                    action(page)
                        .await
                        .map(Some)
                        .map_err(|error| mask_browser_error(error, &self.page_secrets(page)))
                }
                None => Ok(None),
            })
            .await
    }

    /// Open `url`. Its top-level requests — the address, its redirects and
    /// anything the page opens on load — meet the session's site authority
    /// (`hold_sites`, `open_sites`) and the address checks before they are
    /// sent.
    pub async fn navigate(&self, url: &str) -> Result<BrowserObservation, ToolError> {
        self.navigate_with_sites(
            url,
            SiteDecisions::Keep,
            &mut BrowserActionReceipt::default(),
        )
        .await
    }

    pub(crate) async fn navigate_with_sites(
        &self,
        url: &str,
        sites: SiteDecisions,
        receipt: &mut BrowserActionReceipt,
    ) -> Result<BrowserObservation, ToolError> {
        let parsed = parse_browser_url(url)?;
        self.ensure_navigation_is_allowed(&parsed, matches!(sites, SiteDecisions::Ask { .. }))
            .await
            .map_err(|error| {
                let mut error = mask_browser_error(error, &self.registered_values());
                if let ToolError::ExecutionFailed { message, .. } = &mut error {
                    *message = short_detail(message);
                }
                error
            })?;

        let (process, reservation) = {
            let mut state = self.host.lifecycle.lock().await;
            state.forget_ended().await;
            state.sessions.existing(&self.session_id)?;
            let process = state
                .ensure_process(&self.host.config, &self.host.own_port)
                .await?;
            let reservation = state.sessions.reserve(&self.session_id, &process.closed);
            (process, reservation)
        };
        reservation
            .run(self.page_idle, async |slot| {
                let page = match slot {
                    Some(page) => page,
                    None => slot.insert(
                        PageSession::open(&process, &self.session_id, &self.host).await?,
                    ),
                };
                if page.boxes.now().is_some() {
                    return Err(self.answer_first("browser_navigate", page));
                }
                page.release_unfinished_navigation().await;
                self.refresh_site_settings(page);
                let url_before = current_url(&page.page).await.ok();
                let host_before = url_before.as_deref().and_then(host_of);
                let mut hold = self.install_site_decisions(sites);
                if let (Some(hold), Some(host)) = (hold.as_mut(), host_before.as_deref()) {
                    hold.keep(host);
                }
                let previous_frame = page
                    .boxes
                    .unless_open(page.page.execute(GetFrameTreeParams::default()))
                    .await
                    .ok_or_else(|| self.answer_first("browser_navigate", page))?
                    .ok()
                    .map(|tree| tree.result.frame_tree.frame);
                let is_fragment_move = parsed.fragment().is_some()
                    && url_before.as_deref().is_some_and(|before| {
                        before.split('#').next() == Some(&parsed[..url::Position::AfterQuery])
                    });
                let secrets = self.page_secrets(page);
                receipt.start(url_before.as_deref(), None, &secrets, page.no_pictures);
                receipt.request_url(parsed.as_str(), &secrets);
                // A fragment move may cause no intercepted request, so apply
                // the same site policy as a read of the current document here.
                if is_fragment_move
                    && let Some(stopped) = self.site_hop(page).decide(parsed.as_str()).await
                {
                    page.refs.clear();
                    return Err(stopped.into_error("browser_navigate", PagePlace::Stayed, &self.page_secrets(page)).before_execution());
                }
                let fragment_frame = previous_frame.as_ref().filter(|_| is_fragment_move);
                let call = CallOnPage::begin(&page.sites, None);
                let released = {
                    let mut gate = page.sites.lock().unwrap_or_else(|e| e.into_inner());
                    gate.unfinished_navigation = true;
                    gate.released
                };
                // A refused hop fails as aborted, which keeps the page's
                // document but brings no new one for the navigation to
                // finish on, so the refusal, taken below, ends the wait.
                let boxes = Arc::clone(&page.boxes);
                let sites = Arc::clone(&page.sites);
                let went = tokio::select! {
                    biased;
                    () = refused_during(&sites, call.call) => None,
                    // The new page stops loading at its box, or the old one
                    // asks whether to be left. The navigation stays
                    // unfinished, for a call after the answer to release.
                    open = boxes.opens(None) => {
                        let now = current_url(&page.page).await.ok();
                        let landed = now != url_before
                            || previous_frame.as_ref().is_some_and(|before| {
                                open.document
                                    .as_ref()
                                    .is_some_and(|document| *document != before.loader_id)
                            });
                        if landed {
                            receipt.acknowledged = true;
                            if let Some(hold) = hold.as_mut() {
                                hold.left_kept(now.as_deref().and_then(host_of).as_deref());
                            }
                        }
                        let (observation, _) = self
                            .observe_locked(page, BrowserActionKind::Read)
                            .await
                            .map_err(|error| mask_browser_error(error, &self.page_secrets(page)))?;
                        receipt.navigated = Some(landed);
                        receipt.observe(&observation);
                        return Ok(observation);
                    }
                    // Keep listening for both interruptions during recovery.
                    // A document asking a question cannot finish loading.
                    went = async {
                        let result = page.navigate_and_wait(&parsed, fragment_frame.map(|frame| &frame.id)).await;
                        if matches!(result, Err(CdpError::Timeout)) {
                            page.settle().await;
                            let approved = sites.lock().unwrap_or_else(|e| e.into_inner()).released > released;
                            if approved && let Some(frame) = &previous_frame
                                && page.wait_for_approved_document(&frame.loader_id, call.call).await
                            {
                                return Ok(());
                            }
                        }
                        result
                    } => Some(went),
                };
                if went.is_none() {
                    page.release_unfinished_navigation().await;
                } else {
                    sites.lock().unwrap_or_else(|e| e.into_inner()).unfinished_navigation = false;
                }
                if matches!(went, Some(Ok(()))) {
                    receipt.acknowledged = true;
                    receipt.navigated = Some(true);
                    if let Ok(landed) = current_url(&page.page).await {
                        receipt.observe_url(landed, Some(true), &self.page_secrets(page));
                    }
                }
                if !matches!(went, Some(Err(CdpError::Timeout))) {
                    page.settle().await;
                }
                if let Some((stopped, place)) = page
                    .take_refusal(Some(call.call), url_before.as_deref())
                    .await
                {
                    page.refs.clear();
                    return Err(stopped
                        .into_error("browser_navigate", place, &self.page_secrets(page))
                        .after_execution());
                }
                if let Some(went) = went {
                    went.map_err(browser_error("browser_navigate", "failed to navigate"))
                        .map_err(|error| mask_browser_error(error, &self.page_secrets(page)))?;
                }
                receipt.acknowledged = true;
                let landed = current_url(&page.page).await.ok();
                if let Some(hold) = hold.as_mut() {
                    hold.left_kept(landed.as_deref().and_then(host_of).as_deref());
                }
                if let Some(landed) = landed {
                    receipt.observe_url(landed, Some(true), &self.page_secrets(page));
                }
                page.refs.clear();
                // Where a message box leaves this untold, what is masked on the
                // page stays masked.
                let same_document = match fragment_frame {
                    Some(frame) => page
                        .boxes
                        .unless_open(page.page.execute(GetFrameTreeParams::default()))
                        .await
                        .is_none_or(|tree| tree.is_ok_and(|tree| tree.result.frame_tree.frame.loader_id == frame.loader_id)),
                    None => false,
                };
                if !same_document {
                    page.masked_backend_nodes.clear();
                    page.masked_selectors.clear();
                    page.half_masked.clear();
                    page.kept_fields.clear();
                }
                let (observation, _) = self.observe_locked(page, BrowserActionKind::Read).await
                    .map_err(|error| mask_browser_error(error, &self.page_secrets(page)))?;
                receipt.navigated = Some(true);
                receipt.observe(&observation);
                Ok(observation)
            })
            .await
    }

    pub async fn snapshot(&self) -> Result<BrowserObservation, ToolError> {
        self.snapshot_with_sites(SiteDecisions::Keep, &mut BrowserActionReceipt::default())
            .await
    }

    pub(crate) async fn snapshot_with_sites(
        &self,
        sites: SiteDecisions,
        receipt: &mut BrowserActionReceipt,
    ) -> Result<BrowserObservation, ToolError> {
        self.with_existing_page(
            sites,
            "browser_snapshot",
            BrowserActionKind::Read,
            async |page| {
                receipt.start(None, None, &[], page.no_pictures);
                let (observation, _) = self.observe_locked(page, BrowserActionKind::Read).await?;
                receipt.navigated = Some(false);
                receipt.observe(&observation);
                Ok(observation)
            },
        )
        .await?
        .ok_or_else(|| ToolError::ExecutionFailed {
            name: "browser_snapshot".to_string(),
            message: "navigate first with browser_navigate before taking a snapshot".to_string(),
        })
    }

    pub async fn click(
        &self,
        reference: &str,
    ) -> Result<(BrowserObservation, BrowserActionAudit), ToolError> {
        self.click_with_sites(
            reference,
            SiteDecisions::Keep,
            &mut BrowserActionReceipt::default(),
        )
        .await
    }

    pub(crate) async fn click_with_sites(
        &self,
        reference: &str,
        sites: SiteDecisions,
        receipt: &mut BrowserActionReceipt,
    ) -> Result<(BrowserObservation, BrowserActionAudit), ToolError> {
        self.with_existing_page(sites, "browser_act", BrowserActionKind::Action, async |page| {
            if let Some(open) = page.boxes.now() {
                return self
                    .act_on_box(page, &open, Some(reference), BoxInput::Click, receipt)
                    .await;
            }
            if let Some(result) = self
                .act_on_selector_ref(
                    page,
                    reference,
                    receipt,
                    false,
                    None,
                    "(el) => { el.scrollIntoView({block:'center',inline:'center'}); if (el.form && (el.type === 'submit' || el.tagName.toLowerCase() === 'button')) el.form.submit(); else el.click(); }",
                )
                .await?
            {
                return Ok(result);
            }
            self.act_on_ref(page, reference, receipt, false, |object_id| {
                CallFunctionOnParams::builder()
                    .function_declaration(
                        "function () { this.scrollIntoView({block: 'center', inline: 'center'}); this.click(); }",
                    )
                    .object_id(object_id)
                    .user_gesture(true)
                    .await_promise(true)
                    .build()
                    .expect("valid click function")
            })
            .await
        })
        .await?
        .ok_or_else(|| ToolError::ExecutionFailed {
            name: "browser_act".to_string(),
            message: "navigate first with browser_navigate before acting on the page".to_string(),
        })
    }

    pub async fn type_text(
        &self,
        reference: &str,
        text: &str,
        replace: bool,
        submit: bool,
    ) -> Result<(BrowserObservation, BrowserActionAudit), ToolError> {
        self.type_text_with_sites(
            reference,
            TypedText::Plain(text),
            replace,
            submit,
            SiteDecisions::Keep,
            &mut BrowserActionReceipt::default(),
        )
        .await
    }

    /// Enter a registered secret's value on `site`, an origin, as
    /// `type_text` enters text. A field on any other site is left as it is
    /// and the call refused. No later screenshot of the page is written while
    /// the value is anywhere in it.
    pub async fn type_secret(
        &self,
        reference: &str,
        value: &str,
        site: &str,
        replace: bool,
        submit: bool,
    ) -> Result<(BrowserObservation, BrowserActionAudit), ToolError> {
        self.type_text_with_sites(
            reference,
            TypedText::Secret { value, site },
            replace,
            submit,
            SiteDecisions::Keep,
            &mut BrowserActionReceipt::default(),
        )
        .await
    }

    pub(crate) async fn type_text_with_sites(
        &self,
        reference: &str,
        typed: TypedText<'_>,
        replace: bool,
        submit: bool,
        sites: SiteDecisions,
        receipt: &mut BrowserActionReceipt,
    ) -> Result<(BrowserObservation, BrowserActionAudit), ToolError> {
        let text = typed.text();
        self.with_existing_page(sites, "browser_act", BrowserActionKind::Action, async |page| {
            if let Some(open) = page.boxes.now() {
                let input = BoxInput::Type { typed, replace, submit };
                return self
                    .act_on_box(page, &open, Some(reference), input, receipt)
                    .await;
            }
            page.keep_from_view(typed);
            let quoted_text = serde_json::to_string(text).expect("text serialises");
            // `location` is the document's own and no script can replace it,
            // so it is read first: a page of another site gets no chance to
            // see the text.
            let guard = typed.site().map(|site| {
                format!(
                    "if (location.origin !== {}) return {};",
                    json!(site),
                    json!(ANOTHER_SITE)
                )
            });
            if let Some(result) = self
                .act_on_selector_ref(
                    page,
                    reference,
                    receipt,
                    true,
                    guard.as_deref(),
                    &format!(
                        "(el) => {{ el.scrollIntoView({{block:'center',inline:'center'}}); el.focus(); el.value = ({replace} ? '' : el.value) + {quoted_text}; el.dispatchEvent(new InputEvent('input', {{bubbles:true}})); el.dispatchEvent(new Event('change', {{bubbles:true}})); if ({submit} && el.form) el.form.requestSubmit(); }}"
                    ),
                )
                .await?
            {
                return Ok(result);
            }
            let text_value = json!(text);
            self.act_on_ref(page, reference, receipt, true, move |object_id| {
                CallFunctionOnParams::builder()
                    .function_declaration(
                        "function (text, replace, submit, site, anotherSite) {
                            if (site !== null && location.origin !== site) return anotherSite;
                            this.scrollIntoView({block: 'center', inline: 'center'});
                            this.focus();
                            if (replace) {
                                this.value = '';
                                this.dispatchEvent(new InputEvent('input', {bubbles: true, inputType: 'deleteContent'}));
                            }
                            this.value = (replace ? '' : this.value) + String(text);
                            this.dispatchEvent(new InputEvent('input', {bubbles: true, data: String(text)}));
                            this.dispatchEvent(new Event('change', {bubbles: true}));
                            if (submit) {
                                this.dispatchEvent(new KeyboardEvent('keydown', {key: 'Enter', bubbles: true}));
                                const form = this.form;
                                if (form) form.requestSubmit();
                            }
                        }",
                    )
                    .object_id(object_id)
                    .argument(CallArgument::builder().value(text_value.clone()).build())
                    .argument(CallArgument::builder().value(json!(replace)).build())
                    .argument(CallArgument::builder().value(json!(submit)).build())
                    .argument(CallArgument::builder().value(json!(typed.site())).build())
                    .argument(CallArgument::builder().value(json!(ANOTHER_SITE)).build())
                    .user_gesture(true)
                    .await_promise(true)
                    .build()
                    .expect("valid type function")
            })
            .await
        })
        .await?
        .ok_or_else(|| ToolError::ExecutionFailed {
            name: "browser_act".to_string(),
            message: "navigate first with browser_navigate before acting on the page".to_string(),
        })
    }

    pub async fn select(
        &self,
        reference: &str,
        value: &str,
    ) -> Result<(BrowserObservation, BrowserActionAudit), ToolError> {
        self.select_with_sites(
            reference,
            value,
            SiteDecisions::Keep,
            &mut BrowserActionReceipt::default(),
        )
        .await
    }

    pub(crate) async fn select_with_sites(
        &self,
        reference: &str,
        value: &str,
        sites: SiteDecisions,
        receipt: &mut BrowserActionReceipt,
    ) -> Result<(BrowserObservation, BrowserActionAudit), ToolError> {
        self.with_existing_page(sites, "browser_act", BrowserActionKind::Action, async |page| {
            if let Some(open) = page.boxes.now() {
                return self
                    .act_on_box(page, &open, Some(reference), BoxInput::Other, receipt)
                    .await;
            }
            let quoted_value = serde_json::to_string(value).expect("value serialises");
            if let Some(result) = self
                .act_on_selector_ref(
                    page,
                    reference,
                    receipt,
                    false,
                    None,
                    &format!(
                        "(el) => {{ const wanted = {quoted_value}; const option = Array.from(el.options || []).find(o => o.value === wanted || o.label === wanted || o.textContent.trim() === wanted); if (!option) throw new Error('option not found: ' + wanted); el.value = option.value; el.dispatchEvent(new Event('input', {{bubbles:true}})); el.dispatchEvent(new Event('change', {{bubbles:true}})); }}"
                    ),
                )
                .await?
            {
                return Ok(result);
            }
            let option_value = json!(value);
            self.act_on_ref(page, reference, receipt, false, move |object_id| {
                CallFunctionOnParams::builder()
                    .function_declaration(
                        "function (wanted) {
                            this.scrollIntoView({block: 'center', inline: 'center'});
                            this.focus();
                            const wantedString = String(wanted);
                            const options = Array.from(this.options || []);
                            const option = options.find(o => o.value === wantedString || o.label === wantedString || o.textContent.trim() === wantedString);
                            if (!option) throw new Error('option not found: ' + wantedString);
                            this.value = option.value;
                            this.dispatchEvent(new Event('input', {bubbles: true}));
                            this.dispatchEvent(new Event('change', {bubbles: true}));
                        }",
                    )
                    .object_id(object_id)
                    .argument(CallArgument::builder().value(option_value.clone()).build())
                    .user_gesture(true)
                    .await_promise(true)
                    .build()
                    .expect("valid select function")
            })
            .await
        })
        .await?
        .ok_or_else(|| ToolError::ExecutionFailed {
            name: "browser_act".to_string(),
            message: "navigate first with browser_navigate before acting on the page".to_string(),
        })
    }

    pub async fn scroll(
        &self,
        direction: Option<&str>,
        reference: Option<&str>,
    ) -> Result<(BrowserObservation, BrowserActionAudit), ToolError> {
        self.scroll_with_sites(
            direction,
            reference,
            SiteDecisions::Keep,
            &mut BrowserActionReceipt::default(),
        )
        .await
    }

    pub(crate) async fn scroll_with_sites(
        &self,
        direction: Option<&str>,
        reference: Option<&str>,
        sites: SiteDecisions,
        receipt: &mut BrowserActionReceipt,
    ) -> Result<(BrowserObservation, BrowserActionAudit), ToolError> {
        self.with_existing_page(sites, "browser_act", BrowserActionKind::Action, async |page| {
            if let Some(open) = page.boxes.now() {
                return self
                    .act_on_box(page, &open, reference, BoxInput::Other, receipt)
                    .await;
            }
            if let Some(reference) = reference {
                if let Some(result) = self.act_on_selector_ref(
                    page,
                    reference,
                    receipt,
                    false,
                    None,
                    "(el) => el.scrollIntoView({block:'center',inline:'center'})",
                ).await? {
                    return Ok(result);
                }
                return self.act_on_ref(page, reference, receipt, false, |object_id| {
                    CallFunctionOnParams::builder()
                        .function_declaration(
                            "function () { this.scrollIntoView({block:'center',inline:'center'}); }",
                        )
                        .object_id(object_id)
                        .user_gesture(true)
                        .build()
                        .expect("valid scroll-to-ref function")
                }).await;
            }
            let delta = match direction.unwrap_or("down") {
                "down" => 1,
                "up" => -1,
                _ => return Err(ToolError::InvalidParameters {
                    name: "browser_act".to_string(),
                    message: "direction must be \"up\" or \"down\"".to_string(),
                }),
            };
            self.dispatch_action(page, None, receipt, false, None, async |page| {
                page.evaluate_function(format!(
                    "() => window.scrollBy({{top: {} * window.innerHeight * 0.9, behavior: 'instant'}})",
                    delta
                ))
                .await
                .map(drop)
                .map_err(browser_error("browser_act", "failed to scroll page"))
            }).await
        })
        .await?
        .ok_or_else(|| ToolError::ExecutionFailed {
            name: "browser_act".to_string(),
            message: "navigate first with browser_navigate before scrolling".to_string(),
        })
    }

    pub(super) async fn capture_screenshot(&self) -> Result<Option<Vec<u8>>, ToolError> {
        Ok(self
            .with_existing_page(
                SiteDecisions::Keep,
                "browser_act",
                BrowserActionKind::Read,
                async |page| {
                    Ok(page
                        .boxes
                        .unless_open(self.capture_locked(page))
                        .await
                        .transpose()?
                        .flatten())
                },
            )
            .await?
            .flatten()
            .map(|capture| capture.bytes))
    }

    /// The site and address of the document holding the field `reference`
    /// names, which a secret typed there goes to: a frame's own, where the
    /// field is in one. The page is only read: a site the session has to be
    /// asked about again is asked about by the action.
    pub(crate) async fn field_destination(
        &self,
        tool_name: &str,
        reference: &str,
    ) -> Result<swage_tool::tool::SecretDestination, ToolError> {
        let refused = |message: &str| ToolError::ExecutionFailed {
            name: tool_name.to_owned(),
            message: message.to_owned(),
        };
        let reservation = self
            .host
            .lifecycle
            .lock()
            .await
            .sessions
            .existing(&self.session_id)?;
        let Some(reservation) = reservation else {
            return Err(refused(NO_PAGE).before_execution());
        };
        reservation
            .run(self.page_idle, async |slot| {
                let page = slot.as_ref().ok_or_else(|| refused(NO_PAGE))?;
                let url = match page.boxes.now() {
                    Some(open) => page
                        .told_boxes
                        .get(&open.number)
                        .and_then(|told| told.part(reference))
                        .filter(|(part, _)| *part == BoxPart::Reply)
                        .map(|_| open.document_url.clone())
                        .ok_or_else(|| self.answer_first(tool_name, page))?,
                    None => page
                        .boxes
                        .unless_open(field_address(page, tool_name, reference))
                        .await
                        .ok_or_else(|| self.answer_first(tool_name, page))??,
                };
                let mut destination = destination_of(&url).ok_or_else(|| {
                    refused("a secret is entered only in a document that has a web address")
                })?;
                let secrets = self.page_secrets(page);
                mask_record_text(&mut destination.address, &secrets);
                let mut shown = destination.site.clone();
                mask_record_text(&mut shown, &secrets);
                if shown != destination.site {
                    return Err(refused(
                        "the page's address contains a secret and cannot be shown for approval",
                    ));
                }
                Ok(destination)
            })
            .await
            .map_err(ToolError::before_execution)
    }

    async fn capture_locked(
        &self,
        page: &PageSession,
    ) -> Result<Option<CapturedScreenshot>, ToolError> {
        let checked = self.registered_values();
        if page.may_show_secret(&self.page_secrets(page)).await {
            return Ok(None);
        }
        let bytes = page
            .page
            .screenshot(
                CaptureScreenshotParams::builder()
                    .format(CaptureScreenshotFormat::Jpeg)
                    .quality(60)
                    .build(),
            )
            .await
            .map_err(browser_error(
                "browser",
                "failed to capture browser screenshot",
            ))?;
        // Check again for a value that appeared while capture was in progress.
        if page.may_show_secret(&self.page_secrets(page)).await
            || new_secret_values(&checked, &self.registered_values())
        {
            return Ok(None);
        }
        Ok(Some(CapturedScreenshot {
            bytes,
            registered_values: checked,
        }))
    }

    async fn act_on_ref<F>(
        &self,
        page: &mut PageSession,
        reference: &str,
        receipt: &mut BrowserActionReceipt,
        mask_target_after_action: bool,
        build_call: F,
    ) -> Result<(BrowserObservation, BrowserActionAudit), ToolError>
    where
        F: FnOnce(chromiumoxide::cdp::js_protocol::runtime::RemoteObjectId) -> CallFunctionOnParams,
    {
        let tool_name = "browser_act";
        let target = page
            .refs
            .get(reference)
            .cloned()
            .ok_or_else(|| stale_ref_error(tool_name, reference, page.snapshot_seq))?;
        let object_id = page
            .boxes
            .unless_open(resolve_object(
                &page.page,
                target.backend_node_id,
                tool_name,
            ))
            .await
            .ok_or_else(|| self.answer_first(tool_name, page))??;
        self.dispatch_action(page, Some(target), receipt, mask_target_after_action, None, async |page| {
            let called = page
                .execute(build_call(object_id))
                .await
                .map_err(browser_error(
                    tool_name,
                    "that element is no longer on the page — call browser_snapshot for the current state",
                ))?;
            check_action_exception(called.result.exception_details)?;
            check_typed_on_site(called.result.result.value.as_ref())
        }).await
    }

    async fn act_on_selector_ref(
        &self,
        page: &mut PageSession,
        reference: &str,
        receipt: &mut BrowserActionReceipt,
        mask_target_after_action: bool,
        guard: Option<&str>,
        function: &str,
    ) -> Result<Option<(BrowserObservation, BrowserActionAudit)>, ToolError> {
        let tool_name = "browser_act";
        let Some(target) = page.refs.get(reference).cloned() else {
            return Ok(None);
        };
        let Some(selector) = target.selector.clone() else {
            return Ok(None);
        };
        self.dispatch_action(page, Some(target), receipt, mask_target_after_action, None, async |page| {
            page.evaluate_function(format!(
                "() => {{ {} const el = document.querySelector({}); if (!el) throw new Error('element no longer exists'); ({function})(el); }}",
                guard.unwrap_or_default(),
                serde_json::to_string(&selector).expect("selector serialises"),
            ))
            .await
            .map_err(browser_error(
                tool_name,
                "that element is no longer on the page — call browser_snapshot for the current state",
            ))
            .and_then(|called| check_typed_on_site(called.value()))
        })
        .await
        .map(Some)
    }

    /// Use the message box `open` that the page is showing, by a reference
    /// the agent was given with it. Anything else asked of the page waits
    /// until the box is answered.
    async fn act_on_box(
        &self,
        page: &mut PageSession,
        open: &MessageBox,
        reference: Option<&str>,
        input: BoxInput<'_>,
        receipt: &mut BrowserActionReceipt,
    ) -> Result<(BrowserObservation, BrowserActionAudit), ToolError> {
        let tool_name = "browser_act";
        let (part, target) = page
            .told_boxes
            .get(&open.number)
            .zip(reference)
            .and_then(|(told, reference)| told.part(reference))
            .ok_or_else(|| self.answer_first(tool_name, page))?;
        self.check_box_site(page, open, tool_name)
            .await
            .map_err(ToolError::before_execution)?;
        let mut text = page
            .told_boxes
            .get(&open.number)
            .filter(|_| open.shown.kind == BrowserPageDialogKind::Prompt)
            .map(|told| told.reply.clone());
        let accept = match (part, input) {
            (BoxPart::Accept, BoxInput::Click) => true,
            (BoxPart::Dismiss, BoxInput::Click) => false,
            (
                BoxPart::Reply,
                BoxInput::Type {
                    typed,
                    replace,
                    submit,
                },
            ) => {
                if typed.site().is_some_and(|site| {
                    destination_of(&open.document_url)
                        .is_none_or(|destination| destination.site != site)
                }) {
                    return Err(not_on_site());
                }
                page.keep_from_view(typed);
                let reply = text.get_or_insert_default();
                if replace {
                    reply.clear();
                }
                reply.push_str(typed.text());
                if !submit {
                    let url_before = current_url(&page.page).await.ok();
                    // Commit the draft and its receipt together. A submitted
                    // answer goes straight to the site, never through a draft.
                    let Some(told) = page.told_boxes.get_mut(&open.number) else {
                        return Err(self.answer_first(tool_name, page));
                    };
                    told.reply = std::mem::take(reply);
                    receipt.start(
                        open.url.as_deref(),
                        Some(&target),
                        &self.page_secrets(page),
                        page.no_pictures,
                    );
                    receipt.acknowledged = true;
                    return self.observe_action(page, url_before, receipt, false).await;
                }
                true
            }
            _ => return Err(self.answer_first(tool_name, page)),
        };
        let text = text.filter(|_| accept);
        let boxes = Arc::clone(&page.boxes);
        let number = open.number;
        self.dispatch_action(
            page,
            Some(target),
            receipt,
            part == BoxPart::Reply,
            Some(open),
            async |_| {
                let answered = boxes
                    .answer(number, accept, text)
                    .await
                    .map_err(browser_error(
                        tool_name,
                        "failed to answer the website's message box",
                    ))?;
                if answered {
                    return Ok(());
                }
                Err(ToolError::ExecutionFailed {
                    name: tool_name.to_owned(),
                    message: message_box_definition::ALREADY_CLOSED.to_owned(),
                }
                .before_execution())
            },
        )
        .await
    }

    /// `answering` is the message box `command` answers, where
    /// it answers one.
    async fn dispatch_action(
        &self,
        page: &mut PageSession,
        target: Option<RefEntry>,
        receipt: &mut BrowserActionReceipt,
        mask_target_after_action: bool,
        answering: Option<&MessageBox>,
        command: impl AsyncFnOnce(&Page) -> Result<(), ToolError>,
    ) -> Result<(BrowserObservation, BrowserActionAudit), ToolError> {
        let events = page.page.event_listener().await.ok();
        let url_before = current_url(&page.page).await.ok();
        receipt.start(
            answering.map_or(url_before.as_deref(), |open| open.url.as_deref()),
            target.as_ref(),
            &self.page_secrets(page),
            page.no_pictures,
        );
        let mut navigation = ActionNavigation {
            events,
            receipt,
            sites: Arc::clone(&page.sites),
            registered: self.registered_secrets(),
        };
        let boxes = Arc::clone(&page.boxes);
        navigation.receipt.acknowledged = if answering.is_some() {
            // Another box can interrupt an ordinary page command, but it
            // cannot confirm or cancel the answer to the previous one.
            command(&page.page).await?;
            true
        } else {
            tokio::select! {
                biased;
                done = command(&page.page) => { done?; true },
                _ = boxes.opens(None) => false,
            }
        };
        if mask_target_after_action && let Some(target) = &target {
            page.mask_ref_target(target).await;
        }
        page.settle().await;
        navigation.observe_commits();
        let observed = self
            .observe_action(
                page,
                url_before,
                navigation.receipt,
                !mask_target_after_action,
            )
            .await;
        navigation.observe_commits();
        navigation.receipt.answered_window_open =
            answering.and_then(|open| boxes.window_still_open(open));
        let (mut observation, mut audit) = observed.map_err(|error| {
            if answering.is_some() {
                after_box_answer(error, navigation.receipt.answered_window_open)
            } else {
                error
            }
        })?;
        audit.answered_window_open = navigation.receipt.answered_window_open;
        if let Some(still_open) = audit.answered_window_open {
            use message_box_definition::{
                WHEN_CLOSED, WHEN_OPEN, WINDOW_CLOSED, WINDOW_STILL_OPEN,
            };
            let (state, caveat) = if still_open {
                (WINDOW_STILL_OPEN, WHEN_OPEN)
            } else {
                (WINDOW_CLOSED, WHEN_CLOSED)
            };
            let prefix = if observation.message_box.is_none() {
                message_box_definition::MAIN_PAGE
            } else {
                ""
            };
            observation
                .output
                .insert_str(0, &format!("{prefix}{state} {caveat}\n\n"));
        }
        audit.navigated = navigation.receipt.navigated.unwrap_or(false);
        Ok((observation, audit))
    }

    /// The page after an action, or the refusal of a document request the
    /// action started, so a blocked submission is reported as failed. A
    /// frame refused in a page the action opened is told with that page.
    async fn observe_action(
        &self,
        page: &mut PageSession,
        url_before: Option<String>,
        receipt: &mut BrowserActionReceipt,
        screenshot: bool,
    ) -> Result<(BrowserObservation, BrowserActionAudit), ToolError> {
        if let Ok(url) = current_url(&page.page).await {
            let navigated = url_before.as_ref().map(|before| before != &url);
            receipt.observe_url(url, navigated, &self.page_secrets(page));
        }
        let running = page.sites.lock().unwrap_or_else(|e| e.into_inner()).running;
        if let Some((stopped, place)) = page.take_refusal(running, url_before.as_deref()).await {
            page.refs.clear();
            return Err(stopped
                .into_error("browser_act", place, &self.page_secrets(page))
                .after_execution());
        }
        let (observation, actual_url) =
            self.observe_locked(page, BrowserActionKind::Action).await?;
        let navigated = url_before.as_ref().map(|before| before != &actual_url);
        receipt.note_navigation(navigated);
        receipt.observe(&observation);
        let screenshot = if screenshot && self.screenshots_enabled() {
            page.boxes
                .unless_open(self.capture_locked(page))
                .await
                .transpose()
                .map_err(ToolError::after_execution)?
                .flatten()
        } else {
            None
        };
        let audit = BrowserActionAudit {
            url_before: receipt.url_before.clone(),
            url_after: observation.url.clone(),
            title_after: observation.title.clone(),
            target: receipt.target.clone(),
            navigated: navigated.unwrap_or(false),
            answered_window_open: None,
            screenshot,
        };
        Ok((observation, audit))
    }

    async fn observe_locked(
        &self,
        page: &mut PageSession,
        kind: BrowserActionKind,
    ) -> Result<(BrowserObservation, String), ToolError> {
        page.snapshot_seq += 1;
        let boxes = Arc::clone(&page.boxes);
        let (mut observation, actual_url) = tokio::select! {
            biased;
            open = boxes.opens(None) => self.observe_box(page, &open).await?,
            observed = self.observe_page(page, kind) => observed?,
        };
        let stopped =
            std::mem::take(&mut page.sites.lock().unwrap_or_else(|e| e.into_inner()).stopped);
        if !stopped.is_empty() {
            let secrets = self.page_secrets(page);
            let held_back: String = stopped.into_iter().map(|hop| hop.note(&secrets)).collect();
            observation.output.insert_str(0, &held_back);
        }
        if observation.pictures_withheld {
            observation.output.insert_str(
                0,
                &format!("{}\n\n", result_definition::SCREENSHOTS_WITHHELD),
            );
        }
        Ok((observation, actual_url))
    }

    // A blocked call needs no new site approval. Explain the last refusal
    // for this particular box, even if the agent never saw its refs.
    fn answer_first(&self, tool: &str, page: &PageSession) -> ToolError {
        if let Some(open) = page.boxes.now() {
            let refusal = open
                .refusal
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(stopped) = refusal {
                let error = cannot_answer(stopped.into_error(
                    tool,
                    PagePlace::Stayed,
                    &self.page_secrets(page),
                ));
                // The person said that no to the call that asked them.
                return match error {
                    ToolError::Declined { name, told } => ToolError::DeclinedEarlier { name, told },
                    error => error.before_execution(),
                };
            }
            if open.url.is_none() {
                return unknown_box_site(tool).before_execution();
            }
        }
        ToolError::ExecutionFailed {
            name: tool.to_owned(),
            message: message_box_definition::ANSWER_FIRST.to_owned(),
        }
        .before_execution()
    }

    fn refuse_box(
        &self,
        page: &PageSession,
        open: &MessageBox,
        tool: &str,
        stopped: StoppedNavigation,
    ) -> ToolError {
        *open.refusal.lock().unwrap_or_else(|e| e.into_inner()) = Some(stopped.clone());
        cannot_answer(stopped.into_error(tool, PagePlace::Stayed, &self.page_secrets(page)))
    }

    // A box may have opened between calls, in a frame, or while the
    // person had the page. Decide its own address at the point of use.
    async fn check_box_site<'a>(
        &self,
        page: &PageSession,
        open: &'a MessageBox,
        tool: &str,
    ) -> Result<&'a str, ToolError> {
        // Site decisions only apply to web addresses. A box whose site
        // Chromium could not identify must never pass unchecked.
        let url = open.url.as_deref().ok_or_else(|| unknown_box_site(tool))?;
        if let Some(stopped) = self.site_hop(page).decide(url).await {
            return Err(self.refuse_box(page, open, tool, stopped));
        }
        *open.refusal.lock().unwrap_or_else(|e| e.into_inner()) = None;
        Ok(url)
    }

    /// The message box `open` in place of the page, which can be neither read
    /// nor used until it is answered.
    async fn observe_box(
        &self,
        page: &mut PageSession,
        open: &MessageBox,
    ) -> Result<(BrowserObservation, String), ToolError> {
        let mut url = self
            .check_box_site(page, open, "browser_snapshot")
            .await?
            .to_owned();
        let actual_url = current_url(&page.page).await?;
        let registered_values = self.registered_values();
        let secrets = combined_secrets(&page.sites, &registered_values);
        mask_record_text(&mut url, &secrets);
        let mut shown = open.shown.clone();
        mask_record_text(&mut shown.message, &secrets);
        if let Some(suggestion) = &mut shown.suggestion {
            mask_record_text(suggestion, &secrets);
        }
        page.told_boxes
            .retain(|number, _| page.boxes.is_open(*number));
        let reply = page.told_boxes.remove(&open.number).map_or_else(
            || open.shown.suggestion.clone().unwrap_or_default(),
            |told| told.reply,
        );
        let (rendered, told) = message_box::outline(
            open,
            reply,
            &url,
            page.snapshot_seq,
            self.max_snapshot_bytes,
            &secrets,
        );
        page.refs.clear();
        page.told_boxes.insert(told.number, told);
        Ok((
            BrowserObservation {
                output: rendered.output,
                url,
                title: String::new(),
                snapshot_seq: page.snapshot_seq,
                pictures_withheld: page.no_pictures,
                full_snapshot: rendered.full_output,
                refs: rendered.refs,
                registered_values,
                message_box: Some(shown),
            },
            actual_url,
        ))
    }

    async fn observe_page(
        &self,
        page: &mut PageSession,
        kind: BrowserActionKind,
    ) -> Result<(BrowserObservation, String), ToolError> {
        page.page
            .execute(EnableParams::default())
            .await
            .map_err(browser_error(
                "browser_snapshot",
                "failed to enable accessibility tree",
            ))?;
        page.mask_the_rest().await;
        let mut nodes = page
            .page
            .execute(GetFullAxTreeParams::builder().depth(100).build())
            .await
            .map_err(browser_error(
                "browser_snapshot",
                "failed to read accessibility tree",
            ))?
            .result
            .nodes;
        if nodes.len() <= 1 {
            nodes = query_accessibility_tree(&page.page).await?;
        }
        person::keep_fields_drawn_again(page, &nodes)
            .await
            .map_err(browser_error(
                "browser_snapshot",
                "failed to read the page's fields",
            ))?;
        let actual_url = current_url(&page.page).await?;
        let mut url = actual_url.clone();
        let mut title = current_title(&page.page).await?;
        let registered_values = self.registered_values();
        let secrets = combined_secrets(&page.sites, &registered_values);
        mask_record_text(&mut url, &secrets);
        mask_record_text(&mut title, &secrets);
        let snapshot = prepare_snapshot(
            &nodes,
            &url,
            &title,
            page.snapshot_seq,
            &page.masked_backend_nodes,
            &secrets,
        );
        if !snapshot.has_page_content() {
            let nodes = read_dom_snapshot(&page.page, &page.masked_selectors).await?;
            let registered_values = self.registered_values();
            let secrets = combined_secrets(&page.sites, &registered_values);
            mask_record_text(&mut url, &secrets);
            mask_record_text(&mut title, &secrets);
            let rendered = render_dom_snapshot(
                nodes,
                &url,
                &title,
                page.snapshot_seq,
                self.max_snapshot_bytes,
                &secrets,
            );
            page.refs = rendered.refs.clone();
            return Ok((
                BrowserObservation {
                    output: rendered.output,
                    url,
                    title,
                    snapshot_seq: page.snapshot_seq,
                    pictures_withheld: page.no_pictures,
                    full_snapshot: rendered.full_output,
                    refs: rendered.refs,
                    registered_values,
                    message_box: None,
                },
                actual_url,
            ));
        }
        let priority = if snapshot.exceeds(self.max_snapshot_bytes) {
            self.snapshot_priority().await?
        } else {
            render::SnapshotPriority::default()
        };
        let rendered = snapshot.finish(self.max_snapshot_bytes, priority);
        page.refs = rendered.refs.clone();
        let include_output = matches!(kind, BrowserActionKind::Action | BrowserActionKind::Read);
        Ok((
            BrowserObservation {
                output: if include_output {
                    rendered.output
                } else {
                    String::new()
                },
                url,
                title,
                snapshot_seq: page.snapshot_seq,
                pictures_withheld: page.no_pictures,
                full_snapshot: rendered.full_output,
                refs: rendered.refs,
                registered_values,
                message_box: None,
            },
            actual_url,
        ))
    }

    /// Whether the configuration allows the browser on `host` outright
    /// (`tools.browser.allow_hosts`).
    pub(crate) fn host_configured(&self, host: &str) -> bool {
        self.allow_hosts
            .iter()
            .any(|allowed| site_host(allowed) == site_host(host))
    }

    fn refresh_site_settings(&self, page: &PageSession) {
        let mut gate = page.sites.lock().unwrap_or_else(|error| error.into_inner());
        if gate.configured != self.allow_hosts {
            self.host.forget_sites(&self.session_id);
            gate.configured.clone_from(&self.allow_hosts);
        }
    }

    pub(crate) fn registered_secrets(&self) -> &RegisteredSecretValues {
        &self.host.registered_secrets
    }

    pub(crate) fn registered_values(&self) -> Arc<Vec<String>> {
        self.registered_secrets().current()
    }

    fn page_secrets(&self, page: &PageSession) -> Vec<String> {
        combined_secrets(&page.sites, &self.registered_values())
    }

    fn site_hop(&self, page: &PageSession) -> Hop {
        Hop {
            gate: Arc::clone(&page.sites),
            session_id: self.session_id.clone(),
            authorities: Arc::clone(&self.host.sites),
            registered_secrets: self.host.registered_secrets.clone(),
            own_port: self.host.own_port.clone(),
        }
    }

    fn install_site_decisions(&self, sites: SiteDecisions) -> Option<SiteHold> {
        self.host.install_site_decisions(&self.session_id, sites)
    }

    /// `decided` says that the page's sites are each decided for a run as
    /// they are opened. One a run has is opened wherever it leads, but for
    /// the gateway itself.
    async fn ensure_navigation_is_allowed(
        &self,
        url: &Url,
        decided: bool,
    ) -> Result<(), ToolError> {
        if let Some(message) = self.host.own_port.refusal(url).await {
            return Err(ToolError::ExecutionFailed {
                name: "browser_navigate".into(),
                message,
            });
        }
        if decided
            || url
                .host_str()
                .is_some_and(|host| self.host_configured(host))
        {
            return Ok(());
        }
        check_destination(url, "browser_navigate").await
    }
}

pub(crate) async fn check_destination(url: &Url, tool: &str) -> Result<(), ToolError> {
    let host = url.host_str().unwrap_or_default();
    crate::tool::url_fetch::check_url_target(url, tool, |reason| {
        format!("{} {host}: {reason}", result_definition::PRIVATE_ADDRESS)
    })
    .await
}

/// A page whose document requests are held, and the authority that decides
/// them.
struct WatchedPage {
    page: Page,
    main_frame: Option<FrameId>,
    hop: Hop,
    /// The page's frames that Chromium has moved to a process of their own,
    /// each with the call running when it did. The page's session hears no
    /// request of theirs. Kept for the page's lifetime, since going back to
    /// a page Chromium kept brings its frames back unannounced.
    moved_frames: std::sync::Mutex<HashMap<FrameId, Option<u64>>>,
}

/// The pages of one browser whose document requests are held.
type WatchedPages = Arc<std::sync::Mutex<Vec<Weak<WatchedPage>>>>;

/// What was running on a page when one of its requests was held.
struct RunningCall {
    call: Option<u64>,
    acting: Option<LoaderId>,
    /// An action waits for the whole of a request's decision, so that a
    /// refusal is there for it to find.
    _held: Option<HeldSiteQuestion>,
}

impl WatchedPage {
    fn running(&self) -> RunningCall {
        let (call, acting) = {
            let gate = self.hop.gate.lock().unwrap_or_else(|e| e.into_inner());
            (gate.running, gate.acting.clone())
        };
        let held = acting
            .is_some()
            .then(|| HeldSiteQuestion::begin(&self.hop.gate));
        RunningCall {
            call,
            acting,
            _held: held,
        }
    }

    fn moved_frames(&self) -> std::sync::MutexGuard<'_, HashMap<FrameId, Option<u64>>> {
        self.moved_frames.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Decide a held request of the page or of a frame in it, and keep its
    /// refusal where it has one. The page's own is always decided; a
    /// frame's only while an action runs, and otherwise goes on undecided
    /// unless it is to the gateway itself.
    async fn refuses(
        &self,
        event: &EventRequestPaused,
        running: RunningCall,
        window: bool,
    ) -> Option<Refusal> {
        let call = running.call;
        let top_level = window
            || self
                .main_frame
                .as_ref()
                .is_none_or(|frame| *frame == event.frame_id);
        let mut refusal = Refusal::KeepingDocument;
        let stopped = if top_level {
            self.hop
                .decide(&event.request.url)
                .await
                .map(|stopped| StoppedNavigation { call, ..stopped })
        } else if let Some(acted_on) = &running.acting {
            // Which document the frame is part of is read while its request
            // is held, since the page may move on before the site is decided.
            let (stopped, opened_by_call) = tokio::join!(
                self.hop.decide(&event.request.url),
                self.in_newer_document(&event.frame_id, acted_on, call)
            );
            stopped.map(|stopped| StoppedNavigation {
                frame: true,
                opened_by_call,
                call,
                ..stopped
            })
        } else {
            // With no action running the frame is part of a page being
            // opened or left alone, so its refusal is told and fails nothing.
            refusal = Refusal::EndingLoad;
            self.hop
                .refuse_own_address(&event.request.url)
                .await
                .map(|stopped| StoppedNavigation {
                    frame: true,
                    opened_by_call: true,
                    call,
                    ..stopped
                })
        };
        let stopped = stopped?;
        let mut gate = self.hop.gate.lock().unwrap_or_else(|e| e.into_inner());
        gate.record_refusal(stopped);
        gate.refused.notify_waiters();
        Some(refusal)
    }

    /// Whether `frame` is part of a document that has taken the place of
    /// `acted_on` as the page's since `call` began. False where that cannot
    /// be told, as where the frame has gone, so its refusal is told as the
    /// action's own.
    async fn in_newer_document(
        &self,
        frame: &FrameId,
        acted_on: &LoaderId,
        call: Option<u64>,
    ) -> bool {
        match self.page.execute(GetFrameTreeParams::default()).await {
            Ok(tree) => {
                let tree = &tree.result.frame_tree;
                tree.frame.loader_id != *acted_on
                    && (holds_frame(tree, frame) || self.moved_frames().get(frame) == Some(&call))
            }
            Err(error) => {
                debug!(%error, "the page's frames could not be read");
                false
            }
        }
    }
}

/// Every document request, held before it is sent.
fn document_requests() -> RequestPattern {
    RequestPattern {
        url_pattern: Some("*".into()),
        resource_type: Some(ResourceType::Document),
        request_stage: Some(RequestStage::Request),
    }
}

fn hold_requests(patterns: Vec<RequestPattern>) -> FetchEnableParams {
    FetchEnableParams {
        patterns: Some(patterns),
        handle_auth_requests: None,
    }
}

/// How a refused request fails.
#[derive(Debug, Clone, Copy)]
enum Refusal {
    /// As aborted, which leaves the page on the document it had.
    KeepingDocument,
    /// As blocked, which puts Chromium's error page where the document would
    /// have been. A new frame has no document to keep, and one whose first
    /// request is aborted never finishes loading, so opening the page around
    /// it would wait out its deadline.
    EndingLoad,
}

fn refuse_request(event: &EventRequestPaused, refusal: Refusal) -> FailRequestParams {
    let reason = match refusal {
        Refusal::KeepingDocument => ErrorReason::Aborted,
        Refusal::EndingLoad => ErrorReason::BlockedByClient,
    };
    FailRequestParams::new(event.request_id.clone(), reason)
}

/// Hold each top-level document request the page makes until its host is
/// decided: a configured host goes on; any other meets the session's site
/// authority — asked about while a call runs — and then the address
/// checks. A refused request fails unsent and is kept as the gate's stopped
/// navigation. Requests of frames inside the page are held the same way
/// while an action runs, those of frames in another process by
/// `watch_browser`.
async fn watch_sites(page: &Page, hop: Hop, pages: &WatchedPages) -> Result<SiteWatch, ToolError> {
    let failed = || browser_error("browser", "failed to watch the page's navigations");
    let mut paused = page
        .event_listener::<EventRequestPaused>()
        .await
        .map_err(failed())?;
    let mut detached = page
        .event_listener::<EventFrameDetached>()
        .await
        .map_err(failed())?;
    page.execute(hold_requests(vec![document_requests()]))
        .await
        .map_err(failed())?;
    let main_frame = page.mainframe().await.map_err(browser_error(
        "browser",
        "failed to find the page's main frame",
    ))?;
    let watched = Arc::new(WatchedPage {
        page: page.clone(),
        main_frame,
        hop,
        moved_frames: std::sync::Mutex::default(),
    });
    {
        let mut pages = pages.lock().unwrap_or_else(|e| e.into_inner());
        pages.retain(|page| page.strong_count() > 0);
        pages.push(Arc::downgrade(&watched));
    }
    Ok(SiteWatch(tokio::spawn(async move {
        loop {
            let event = tokio::select! {
                Some(event) = detached.next() => {
                    if event.reason == FrameDetachedReason::Swap {
                        let call = watched
                            .hop
                            .gate
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .running;
                        watched.moved_frames().insert(event.frame_id.clone(), call);
                    }
                    continue;
                }
                Some(event) = paused.next() => event,
                else => break,
            };
            let running = watched.running();
            let watched = Arc::clone(&watched);
            // Each request is decided on its own, so one waiting on a person
            // holds back no other.
            tokio::spawn(async move {
                let answered = if let Some(refusal) = watched.refuses(&event, running, false).await
                {
                    let refuse = refuse_request(&event, refusal);
                    watched.page.execute(refuse).await.map(drop)
                } else {
                    let go_on = ContinueRequestParams::new(event.request_id.clone());
                    watched.page.execute(go_on).await.map(drop)
                };
                if let Err(error) = answered {
                    debug!(%error, "a held page request could not be released");
                }
            });
        }
    })))
}

/// Hold a window's document requests for the same decision as its opener's.
/// Hold the requests of frames Chromium has moved to a process of their own,
/// which only the browser itself hears, as `watch_sites` holds those of the
/// other frames in their page. A frame nested inside a moved one is known to
/// neither watch, and its site goes undecided. The browser hears every other
/// document request too, after the page's own watch has let it go on.
///
/// Whatever asks for it, and whatever kind of request it is, one to the
/// gateway's own address fails here. A page's own watch refuses its documents
/// first, so that the refusal is told; this one catches a script's or an
/// image's request, a nested frame's and a page another opened.
async fn watch_browser(
    browser: Arc<RwLock<Browser>>,
    pages: WatchedPages,
    windows: ListenedPages,
    own_port: OwnPort,
) -> Result<SiteWatch, ToolError> {
    let failed = || browser_error("browser", "failed to watch the browser's frames");
    let mut paused = {
        let browser = browser.read().await;
        let paused = browser
            .event_listener::<EventRequestPaused>()
            .await
            .map_err(failed())?;
        browser
            .execute(hold_requests(
                std::iter::once(document_requests())
                    .chain(own_port.request_patterns())
                    .collect(),
            ))
            .await
            .map_err(failed())?;
        paused
    };
    Ok(SiteWatch(tokio::spawn(async move {
        while let Some(event) = paused.next().await {
            let owner = windows.page_of_window(event.frame_id.as_ref());
            let held = pages
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .filter_map(Weak::upgrade)
                .find(|page| {
                    event.resource_type == ResourceType::Document
                        && (owner.as_ref() == Some(page.page.target_id())
                            || page.moved_frames().contains_key(&event.frame_id))
                })
                .map(|page| (page.running(), page));
            let browser = Arc::clone(&browser);
            let own_port = own_port.clone();
            tokio::spawn(async move {
                let refused = match held {
                    Some((running, page)) => page.refuses(&event, running, owner.is_some()).await,
                    None => refuses_own_address(&own_port, &event.request.url)
                        .await
                        .then_some(Refusal::EndingLoad),
                };
                let browser = browser.read().await;
                let answered = if let Some(refusal) = refused {
                    let refuse = refuse_request(&event, refusal);
                    browser.execute(refuse).await.map(drop)
                } else {
                    let go_on = ContinueRequestParams::new(event.request_id.clone());
                    browser.execute(go_on).await.map(drop)
                };
                if let Err(error) = answered {
                    debug!(%error, "a held frame request could not be released");
                }
            });
        }
    })))
}

async fn refuses_own_address(own_port: &OwnPort, url: &str) -> bool {
    let Ok(url) = Url::parse(url) else {
        return false;
    };
    let refusal = own_port.refusal(&url).await;
    if let Some(reason) = &refusal {
        warn!(%reason, "refused a request from a page in the agent's browser");
    }
    refusal.is_some()
}

fn holds_frame(tree: &FrameTree, frame: &FrameId) -> bool {
    tree.child_frames
        .iter()
        .flatten()
        .any(|child| child.frame.id == *frame || holds_frame(child, frame))
}

fn check_action_exception(
    exception: Option<chromiumoxide::cdp::js_protocol::runtime::ExceptionDetails>,
) -> Result<(), ToolError> {
    if let Some(exception) = exception {
        return Err(ToolError::ExecutionFailed {
            name: "browser_act".to_owned(),
            message: format!("the page could not complete the action: {}", exception.text),
        });
    }
    Ok(())
}

fn combined_secrets(gate: &std::sync::Mutex<SiteGate>, registered: &[String]) -> Vec<String> {
    let mut values = gate
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .typed_secrets
        .clone();
    values.extend_from_slice(registered);
    values.sort_unstable_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    values.dedup();
    values
}

pub(crate) fn new_secret_values(checked: &[String], current: &[String]) -> bool {
    current != checked && current.iter().any(|value| !checked.contains(value))
}

fn mask_ref(entry: &mut RefEntry, secrets: &[String]) {
    mask_record_text(&mut entry.name, secrets);
    mask_record_text(&mut entry.role, secrets);
}

fn mask_browser_error(mut error: ToolError, secrets: &[String]) -> ToolError {
    if let Some(message) = browser_error_message(&mut error) {
        mask_record_text(message, secrets);
    }
    error
}

fn browser_error_message(mut inner: &mut ToolError) -> Option<&mut String> {
    loop {
        match inner {
            ToolError::ExecutionFailed { message, .. }
            | ToolError::InvalidParameters { message, .. }
            | ToolError::WaitsForYes { told: message, .. }
            | ToolError::Declined { told: message, .. }
            | ToolError::DeclinedEarlier { told: message, .. } => {
                return Some(message);
            }
            ToolError::BeforeExecution { source }
            | ToolError::AfterExecution { source }
            | ToolError::ExecutionUncertain { source } => inner = source,
            _ => return None,
        }
    }
}

/// Whether a DOM snapshot shows a secret or leaves part of a page unread
/// after the browser entered a secret there. Frames rendered in another
/// process can be absent from the snapshot and can receive values from
/// the page, for example through a cross-site message.
fn snapshot_may_hold(
    snapshot: &chromiumoxide::cdp::browser_protocol::dom_snapshot::CaptureSnapshotReturns,
    secrets: &[String],
    typed_secret: bool,
) -> bool {
    const FRAMES: [&str; 5] = ["IFRAME", "FRAME", "OBJECT", "EMBED", "FENCEDFRAME"];
    let strings = &snapshot.strings;
    if strings
        .iter()
        .any(|text| mask_record_text(&mut text.clone(), secrets))
    {
        return true;
    }
    typed_secret
        && snapshot.documents.iter().any(|document| {
            let nodes = &document.nodes;
            let read: HashSet<i64> = nodes
                .content_document_index
                .as_ref()
                .map(|documents| documents.index.iter().copied().collect())
                .unwrap_or_default();
            nodes
                .node_name
                .iter()
                .flatten()
                .enumerate()
                .any(|(node, name)| {
                    usize::try_from(*name.inner())
                        .ok()
                        .and_then(|name| strings.get(name))
                        .is_some_and(|name| FRAMES.contains(&name.to_ascii_uppercase().as_str()))
                        && !i64::try_from(node).is_ok_and(|node| read.contains(&node))
                })
        })
}

fn snapshot_holds_field(
    snapshot: &chromiumoxide::cdp::browser_protocol::dom_snapshot::CaptureSnapshotReturns,
    fields: &HashSet<BackendNodeId>,
) -> bool {
    snapshot.documents.iter().any(|document| {
        document
            .nodes
            .backend_node_id
            .iter()
            .flatten()
            .any(|node| fields.contains(node))
    })
}

const NO_PAGE: &str = "navigate first with browser_navigate before acting on the page";

/// What the browser enters when typing: text the call gave, or a registered
/// secret's value, which no later screenshot of the page may show.
#[derive(Clone, Copy)]
pub(crate) enum TypedText<'a> {
    Plain(&'a str),
    Secret {
        value: &'a str,
        /// The one site the value may be entered on, as an origin. The field
        /// takes it only where its own document is of that origin.
        site: &'a str,
    },
}

impl<'a> TypedText<'a> {
    fn text(self) -> &'a str {
        match self {
            Self::Plain(text) | Self::Secret { value: text, .. } => text,
        }
    }

    /// The origin the field's document must have, where the text is for one.
    fn site(self) -> Option<&'a str> {
        match self {
            Self::Plain(_) => None,
            Self::Secret { site, .. } => Some(site),
        }
    }
}

/// What the function that types into a field answers instead of typing, where
/// the field's document is not of the site the text is for.
const ANOTHER_SITE: &str = "another-site";

fn check_typed_on_site(answer: Option<&serde_json::Value>) -> Result<(), ToolError> {
    if answer.and_then(serde_json::Value::as_str) == Some(ANOTHER_SITE) {
        return Err(not_on_site());
    }
    Ok(())
}

fn not_on_site() -> ToolError {
    ToolError::ExecutionFailed {
        name: "browser_act".to_owned(),
        message: "the field is not on the site the secret was to be entered on, so it was not entered — call browser_snapshot for the current state".into(),
    }
    .before_execution()
}

/// What an action does to its element, as a message box can take it.
enum BoxInput<'a> {
    Click,
    Type {
        typed: TypedText<'a>,
        replace: bool,
        submit: bool,
    },
    /// Nothing a box has a part for.
    Other,
}

fn unknown_box_site(tool_name: &str) -> ToolError {
    cannot_answer(ToolError::ExecutionFailed {
        name: tool_name.to_owned(),
        message: "the site that opened the message box could not be identified".into(),
    })
}

/// Keep the recovery steps within the model's error budget.
fn after_box_answer(mut error: ToolError, window_open: Option<bool>) -> ToolError {
    if let Some(still_open) = window_open
        && let Some(message) = browser_error_message(&mut error)
    {
        let state = if still_open {
            message_box_definition::ERROR_WINDOW_STILL_OPEN
        } else {
            message_box_definition::ERROR_WINDOW_CLOSED
        };
        *message = short_detail(&format!("{state} {message}"));
    }
    error.after_execution()
}

fn cannot_answer(mut error: ToolError) -> ToolError {
    if let ToolError::ExecutionFailed { message, .. } | ToolError::Declined { told: message, .. } =
        &mut error
    {
        *message = short_detail(&format!(
            "{} {message}",
            message_box_definition::CANNOT_ANSWER
        ));
    }
    error
}

/// Bound a notice only after masking, so a cut cannot leave part of a secret.
fn short_detail(message: &str) -> String {
    use swage_agent::agent::MAX_MODEL_TOOL_ERROR_DETAIL_CHARS as LIMIT;
    let mut line = message.replace(['\r', '\n'], " ");
    if let Some((end, _)) = line.char_indices().nth(LIMIT) {
        line.truncate(end);
        line.pop();
        line.push('…');
    }
    line
}

/// Resolves once a request `call` started has been refused. A refusal that
/// belongs to another call does not end the wait.
async fn refused_during(gate: &Arc<std::sync::Mutex<SiteGate>>, call: u64) {
    let refused = Arc::clone(&gate.lock().unwrap_or_else(|e| e.into_inner()).refused);
    loop {
        let refusal = refused.notified();
        tokio::pin!(refusal);
        refusal.as_mut().enable();
        if gate
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .has_refusal(call)
        {
            return;
        }
        refusal.await;
    }
}

fn host_of(url: &str) -> Option<String> {
    Url::parse(url).ok()?.host_str().map(site_host)
}

/// The address of the document holding the element `reference` names. A
/// script cannot replace `location`, so the page has no say in it.
async fn field_address(
    page: &PageSession,
    tool_name: &str,
    reference: &str,
) -> Result<String, ToolError> {
    let target = page
        .refs
        .get(reference)
        .ok_or_else(|| stale_ref_error(tool_name, reference, page.snapshot_seq))?;
    if target.selector.is_some() {
        // A selector names an element of the page's own document.
        return current_url(&page.page).await;
    }
    let object_id = resolve_object(&page.page, target.backend_node_id, tool_name).await?;
    let read = page
        .page
        .execute(
            CallFunctionOnParams::builder()
                .function_declaration("function () { return location.href; }")
                .object_id(object_id)
                .build()
                .expect("valid address function"),
        )
        .await
        .map_err(browser_error(
            tool_name,
            "that element is no longer on the page — call browser_snapshot for the current state",
        ))?;
    read.result
        .result
        .value
        .as_ref()
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| ToolError::ExecutionFailed {
            name: tool_name.to_owned(),
            message: "the address of the page holding that element could not be read".into(),
        })
}

/// Where a secret typed into the document at `url` goes: its origin, and the
/// address without the parts that can carry a credential or a disguise
/// (user, query and fragment), cut short where a page made it long. `None`
/// for a page of no website.
fn destination_of(url: &str) -> Option<swage_tool::tool::SecretDestination> {
    const LONGEST_PATH: usize = 200;
    let url = Url::parse(url).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let site = url.origin().ascii_serialization();
    let mut path: String = url.path().chars().take(LONGEST_PATH).collect();
    if path.len() < url.path().len() {
        path.push('…');
    }
    Some(swage_tool::tool::SecretDestination {
        address: format!("{site}{path}"),
        site,
    })
}

/// The policy for a page's document requests and its current document.
struct Hop {
    gate: Arc<std::sync::Mutex<SiteGate>>,
    session_id: String,
    authorities: Arc<SiteAuthorities>,
    registered_secrets: RegisteredSecretValues,
    own_port: OwnPort,
}

enum HopAuthority {
    Check,
    Ask {
        asker: tokio::sync::mpsc::UnboundedSender<SiteRequest>,
        generation: Arc<()>,
    },
    Refuse,
}

impl Hop {
    /// The stopped navigation where `url` is the gateway's own address,
    /// which no setting and no answer opens.
    async fn refuse_own_address(&self, url: &str) -> Option<StoppedNavigation> {
        let parsed = Url::parse(url).ok()?;
        let reason = self.own_port.refusal(&parsed).await?;
        Some(StoppedNavigation {
            url: url.to_string(),
            host: site_host(parsed.host_str()?),
            refusal: SiteRefusal::Rejected(reason),
            frame: false,
            opened_by_call: false,
            call: None,
        })
    }

    /// Whether access to `url` may go on: `None` where it may,
    /// the stopped navigation where it may not.
    async fn decide(&self, url: &str) -> Option<StoppedNavigation> {
        let parsed = Url::parse(url).ok()?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return None;
        }
        if let Some(stopped) = self.refuse_own_address(url).await {
            return Some(stopped);
        }
        let host = site_host(parsed.host_str()?);
        let configured = {
            let gate = self.gate.lock().unwrap_or_else(|error| error.into_inner());
            if gate.with_person {
                return None;
            }
            gate.configured
                .iter()
                .any(|allowed| site_host(allowed) == host)
        };
        let stopped = |refusal| {
            Some(StoppedNavigation {
                url: url.to_string(),
                host: host.clone(),
                refusal,
                frame: false,
                opened_by_call: false,
                call: None,
            })
        };
        // The settings open no site that waits for the person's yes, so its
        // run is asked about that one while a call works.
        let site = Resource::site(&host);
        let authority = match self
            .authorities
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&self.session_id)
        {
            None | Some(SiteAuthority::Open) if configured => return None,
            None | Some(SiteAuthority::Open) => HopAuthority::Check,
            Some(SiteAuthority::Decided { hosts, waiting, .. })
                if hosts.contains(&host)
                    || configured && !waiting.iter().any(|listed| listed.covers(&site)) =>
            {
                return None;
            }
            Some(SiteAuthority::Decided {
                asker: Some(asker),
                generation,
                ..
            }) => HopAuthority::Ask {
                asker: asker.clone(),
                generation: Arc::clone(generation),
            },
            Some(SiteAuthority::Decided { asker: None, .. }) => HopAuthority::Refuse,
        };
        let permitted = match authority {
            HopAuthority::Check => true,
            HopAuthority::Refuse => false,
            HopAuthority::Ask { asker, generation } => {
                let secrets = combined_secrets(&self.gate, &self.registered_secrets.current());
                let mut reported_host = host.clone();
                mask_record_text(&mut reported_host, &secrets);
                let mut reported_url = url.to_owned();
                mask_record_text(&mut reported_url, &secrets);
                let (reply, answer) = tokio::sync::oneshot::channel();
                let _held = HeldSiteQuestion::begin(&self.gate);
                let outcome = match asker.send(SiteRequest {
                    url: url.to_string(),
                    host: host.clone(),
                    reported_url,
                    reported_host,
                    reply,
                }) {
                    Ok(()) => answer.await.ok(),
                    Err(_) => None,
                };
                let mut gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
                match outcome {
                    Some(SiteAnswer::Go) => {
                        gate.released += 1;
                        drop(gate);
                        if let Some(SiteAuthority::Decided {
                            hosts,
                            generation: current,
                            ..
                        }) = self
                            .authorities
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .get_mut(&self.session_id)
                            && Arc::ptr_eq(&generation, current)
                        {
                            hosts.insert(host.clone());
                        }
                        return None;
                    }
                    Some(SiteAnswer::Refused(reason)) => {
                        return stopped(SiteRefusal::Rejected(reason));
                    }
                    Some(SiteAnswer::Declined) => return stopped(SiteRefusal::Declined),
                    Some(SiteAnswer::Unanswered) => return stopped(SiteRefusal::Unanswered),
                    Some(SiteAnswer::Waiting(told)) => return stopped(SiteRefusal::Waiting(told)),
                    None => return stopped(SiteRefusal::Cancelled),
                }
            }
        };
        // Between calls the request stays blocked. Only suggest asking
        // about the site if permission could let this address through, as it
        // does wherever a site the settings open leads.
        if configured {
            return stopped(SiteRefusal::NoDecision);
        }
        match check_destination(&parsed, "browser_navigate").await {
            Ok(()) if permitted => None,
            Ok(()) => stopped(SiteRefusal::NoDecision),
            Err(ToolError::ExecutionFailed { message, .. }) => {
                stopped(SiteRefusal::Rejected(message))
            }
            Err(error) => stopped(SiteRefusal::Rejected(error.to_string())),
        }
    }
}

impl PageSession {
    async fn open(
        process: &BrowserProcess,
        session_id: &str,
        host: &BrowserHost,
    ) -> Result<Self, ToolError> {
        let page = process
            .browser
            .read()
            .await
            .new_page("about:blank")
            .await
            .map_err(browser_error("browser", "failed to create browser page"))?;
        let boxes = process
            .listened_pages
            .listen(&page)
            .await
            .map_err(browser_error(
                "browser",
                "failed to listen for the page's message boxes",
            ))?;
        let sites = Arc::new(std::sync::Mutex::new(SiteGate::default()));
        let site_watch = watch_sites(
            &page,
            Hop {
                gate: Arc::clone(&sites),
                session_id: session_id.to_string(),
                authorities: Arc::clone(&host.sites),
                registered_secrets: host.registered_secrets.clone(),
                own_port: host.own_port.clone(),
            },
            &process.watched_pages,
        )
        .await?;
        Ok(Self {
            id: uuid::Uuid::new_v4(),
            page,
            sites,
            _site_watch: site_watch,
            released_seen: 0,
            refs: HashMap::new(),
            masked_backend_nodes: HashSet::new(),
            masked_selectors: HashSet::new(),
            half_masked: Vec::new(),
            kept_fields: HashSet::new(),
            hidden: None,
            no_pictures: false,
            snapshot_seq: 0,
            boxes,
            told_boxes: HashMap::new(),
        })
    }

    /// Keep a secret about to be typed out of what the agent is shown of the
    /// page from here on.
    fn keep_from_view(&self, typed: TypedText<'_>) {
        if let TypedText::Secret { value, .. } = typed
            && !value.is_empty()
        {
            let mut gate = self.sites.lock().unwrap_or_else(|e| e.into_inner());
            gate.entered_secret = true;
            if !gate.typed_secrets.iter().any(|kept| kept == value) {
                gate.typed_secrets.push(value.to_owned());
            }
        }
    }

    /// The refusal that fails `call`, with where the page is now. The
    /// address is read first, so a call dropped meanwhile leaves the refusal
    /// to be told with the next observation.
    async fn take_refusal(
        &self,
        call: Option<u64>,
        before: Option<&str>,
    ) -> Option<(StoppedNavigation, PagePlace)> {
        let gate = || self.sites.lock().unwrap_or_else(|e| e.into_inner());
        if !gate().has_refusal(call?) {
            return None;
        }
        let place = match (before, current_url(&self.page).await) {
            (Some(before), Ok(now)) if now == before => PagePlace::Stayed,
            (Some(_), Ok(now)) => PagePlace::MovedTo(now),
            _ => PagePlace::Unknown,
        };
        let stopped = gate().take_refusal(call)?;
        Some((stopped, place))
    }

    /// Whether a new main document, loaded in full, replaced the one with
    /// `previous_loader` within the load timeout; false where a site was
    /// refused meanwhile or Chromium shows an error page.
    async fn wait_for_approved_document(&self, previous_loader: &LoaderId, call: u64) -> bool {
        tokio::time::timeout(APPROVED_NAVIGATION_LOAD_TIMEOUT, async {
            loop {
                if self
                    .sites
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .has_refusal(call)
                {
                    return Ok::<_, CdpError>(false);
                }
                let frame = self
                    .page
                    .execute(GetFrameTreeParams::default())
                    .await?
                    .result
                    .frame_tree
                    .frame;
                if frame.loader_id != *previous_loader {
                    if frame.unreachable_url.is_some() || frame.url.starts_with("chrome-error:") {
                        return Ok(false);
                    }
                    if self
                        .page
                        .evaluate("document.readyState")
                        .await?
                        .into_value::<String>()?
                        == "complete"
                    {
                        return Ok(true);
                    }
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .is_ok_and(|result| result.unwrap_or(false))
    }

    /// Release a navigation an earlier `browser_navigate` gave up on, so this
    /// call's own does not wait behind it. A page showing a message box keeps
    /// it for a call after the answer.
    async fn release_unfinished_navigation(&self) {
        let gate = || self.sites.lock().unwrap_or_else(|e| e.into_inner());
        let unfinished = gate().unfinished_navigation;
        if unfinished
            && self
                .boxes
                .unless_open(self.release_abandoned_navigation())
                .await
                .unwrap_or(false)
        {
            gate().unfinished_navigation = false;
        }
    }

    /// End chromiumoxide's wait for a navigation that a refusal stopped.
    /// It tracks a `Page.navigate` until the main frame has a `load`
    /// lifecycle event and either a new document or a navigation within
    /// the one it has, and holds every later navigation of the page behind
    /// it until its deadline. An aborted navigation brings neither, and its
    /// start cleared the frame's `load`. Replacing the current history entry
    /// with itself is a navigation within the document that changes nothing
    /// the page can see, run in a world of its own that the page's scripts
    /// cannot reach; enabling lifecycle events again has Chromium report the
    /// document's `load` once more.
    async fn release_abandoned_navigation(&self) -> bool {
        use chromiumoxide::cdp::browser_protocol::page::CreateIsolatedWorldParams;
        use chromiumoxide::cdp::js_protocol::runtime::EvaluateParams;
        let released = async {
            let frame = self
                .page
                .execute(GetFrameTreeParams::default())
                .await?
                .result
                .frame_tree
                .frame
                .id;
            let world = self
                .page
                .execute(CreateIsolatedWorldParams::new(frame))
                .await?
                .result
                .execution_context_id;
            self.page
                .execute(
                    EvaluateParams::builder()
                        .expression("history.replaceState(history.state, '')")
                        .context_id(world)
                        .build()
                        .map_err(CdpError::msg)?,
                )
                .await?;
            self.page
                .execute(SetLifecycleEventsEnabledParams::new(true))
                .await
                .map(drop)
        };
        match released.await {
            Ok(()) => true,
            Err(error) => {
                debug!(%error, "a refused navigation could not be released");
                false
            }
        }
    }

    async fn navigate_and_wait(
        &self,
        url: &Url,
        fragment_frame: Option<&FrameId>,
    ) -> Result<(), CdpError> {
        let navigate = self.page.goto(NavigateParams::new(url.as_str()));
        let Some(frame) = fragment_frame else {
            return navigate.await.map(drop);
        };
        let mut events = self
            .page
            .event_listener::<EventNavigatedWithinDocument>()
            .await?;
        // Chromiumoxide clears the frame's load state when navigation starts.
        // A fragment move has no new load event. Replay the current document's
        // lifecycle after the browser confirms the move so its wait can finish.
        let replay_lifecycle = async {
            while let Some(event) = events.next().await {
                if &event.frame_id == frame {
                    if let Err(error) = self
                        .page
                        .execute(SetLifecycleEventsEnabledParams::new(true))
                        .await
                    {
                        debug!(%error, "the fragment navigation lifecycle could not be replayed");
                    }
                    break;
                }
            }
        };
        tokio::pin!(navigate);
        tokio::select! {
            result = &mut navigate => result.map(drop),
            () = replay_lifecycle => navigate.await.map(drop),
        }
    }

    /// Wait for the page after an action: the usual settle, and longer
    /// while a navigation it started waits on its site's decision or has
    /// just been let go on.
    async fn settle(&mut self) {
        tokio::time::sleep(LOAD_SETTLE).await;
        loop {
            let (held, released) = {
                let gate = self.sites.lock().unwrap_or_else(|e| e.into_inner());
                (gate.held, gate.released)
            };
            if held == 0 && released == self.released_seen {
                break;
            }
            self.released_seen = released;
            tokio::time::sleep(LOAD_SETTLE).await;
        }
    }

    /// Check the browser's DOM snapshot for visible secret values. After
    /// the browser has entered a secret, unreadable frames also prevent a
    /// capture, and so they do on the document the person handed back having
    /// typed a password or a code: one the website goes on to was never given
    /// it. If the whole snapshot fails, there is no evidence that its readable
    /// content is clear.
    async fn may_show_secret(&self, secrets: &[String]) -> bool {
        use chromiumoxide::cdp::browser_protocol::dom_snapshot::CaptureSnapshotParams;
        if self.no_pictures {
            return true;
        }
        if secrets.is_empty() && self.kept_fields.is_empty() {
            return false;
        }
        // Chromium requires the style list, and the client leaves an empty
        // one out of the request, so one style is asked for.
        let snapshot = CaptureSnapshotParams::new(vec!["visibility".into()]);
        match self.page.execute(snapshot).await {
            Ok(snapshot) => {
                let entered_secret = self
                    .sites
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .entered_secret;
                let typed_secret = entered_secret
                    || self
                        .hidden
                        .as_ref()
                        .is_some_and(|hidden| hidden.on_original);
                snapshot_holds_field(&snapshot.result, &self.kept_fields)
                    || snapshot_may_hold(&snapshot.result, secrets, typed_secret)
            }
            Err(error) => {
                debug!(%error, "the page could not be read for secrets");
                true
            }
        }
    }

    async fn mask_ref_target(&mut self, target: &RefEntry) {
        // AX and DOM fallback snapshots use different native identifiers. Keep
        // both populated where possible so a masked field stays masked when the
        // renderer changes path later in the session.
        if target.backend_node_id != BackendNodeId::new(0) {
            self.masked_backend_nodes.insert(target.backend_node_id);
        }
        if let Some(selector) = &target.selector {
            self.masked_selectors.insert(selector.clone());
        }
        self.half_masked.push(target.clone());
        self.mask_the_rest().await;
    }

    /// Mask each half-masked field under its other name too. One stays half
    /// masked where a message box holds up the page's answer.
    async fn mask_the_rest(&mut self) {
        while let Some(target) = self.half_masked.last().cloned() {
            let known = self
                .boxes
                .unless_open(async {
                    match &target.selector {
                        None => selector_for_backend_node(&self.page, target.backend_node_id)
                            .await
                            .map(|selector| (selector, None)),
                        Some(selector) if target.backend_node_id == BackendNodeId::new(0) => {
                            backend_node_for_selector(&self.page, selector)
                                .await
                                .map(|node| (None, node))
                        }
                        Some(_) => Ok((None, None)),
                    }
                })
                .await;
            let Some(known) = known else {
                return;
            };
            // One the page no longer has is shown by neither.
            if let Ok((selector, node)) = known {
                self.masked_selectors.extend(selector);
                self.masked_backend_nodes.extend(node);
            }
            self.half_masked.pop();
        }
    }
}

async fn spawn_browser(
    config: &BrowserConfig,
    own_port: &OwnPort,
    no_sandbox: bool,
) -> Result<Arc<BrowserProcess>, ToolError> {
    let binary = resolve_browser_binary(config.binary_path.as_deref())?;
    let profile = config.profile_root.join(DEFAULT_PROFILE);
    tokio::fs::create_dir_all(&profile)
        .await
        .map_err(|error| ToolError::ExecutionFailed {
            name: "browser".to_string(),
            message: format!(
                "failed to create browser profile '{}': {error}",
                profile.display()
            ),
        })?;
    tighten_profile_permissions(&profile).await?;
    fetch_nothing_ahead(&profile).await?;
    forget_open_tabs(&profile).await?;

    let mut command = chromium_command(&binary, &profile, no_sandbox);
    command.stderr(Stdio::piped());
    let pipe_failed = |error: std::io::Error| ToolError::ExecutionFailed {
        name: "browser".to_string(),
        message: format!("failed to make the pipe that drives Chromium: {error}"),
    };
    let mut devtools = devtools_pipe::DevToolsPipe::attach(&mut command).map_err(pipe_failed)?;
    let mut child =
        ChildProcessManager::spawn(command).map_err(|error| ToolError::ExecutionFailed {
            name: "browser".to_string(),
            message: format!("failed to start Chromium: {error}"),
        })?;
    let mut error_output = BrowserErrorOutput::drain(child.take_stderr());
    let closed = CancellationToken::new();
    let listened_pages = devtools.listened_pages();
    let connected = match wait_for_devtools(&mut devtools, &mut child, &mut error_output).await {
        Ok(()) => async {
            let windows = devtools.hold_windows().await?;
            Ok((devtools.into_address(closed.clone()).await?, windows))
        }
        .await
        .map_err(pipe_failed),
        Err(error) => Err(error),
    };
    let (endpoint, windows) = match connected {
        Ok(connected) => connected,
        Err(error) => {
            cleanup_failed_startup_process(
                child,
                Duration::from_secs(2),
                "failed to clean up Chromium after DevTools startup failure",
            )
            .await;
            return Err(error);
        }
    };
    let (browser, mut handler) = match Browser::connect(endpoint).await.map_err(browser_error(
        "browser",
        "failed to connect to Chromium DevTools",
    )) {
        Ok(connected) => connected,
        Err(error) => {
            cleanup_failed_startup_process(
                child,
                Duration::from_secs(2),
                "failed to clean up Chromium after DevTools connection failure",
            )
            .await;
            return Err(error);
        }
    };
    let connection = closed.clone().drop_guard();
    let handler = tokio::spawn(async move {
        let _connection = connection;
        while let Some(event) = handler.next().await {
            if let Err(error) = event {
                debug!(%error, "browser CDP handler event failed");
            }
        }
    });
    let browser = Arc::new(RwLock::new(browser));
    let watched_pages = WatchedPages::default();
    let frame_watch = match watch_browser(
        Arc::clone(&browser),
        Arc::clone(&watched_pages),
        listened_pages.clone(),
        own_port.clone(),
    )
    .await
    {
        Ok(watch) => watch,
        Err(error) => {
            handler.abort();
            cleanup_failed_startup_process(
                child,
                Duration::from_secs(2),
                "failed to clean up Chromium after its frames could not be watched",
            )
            .await;
            return Err(error);
        }
    };
    let windows = tokio::spawn(
        listened_pages
            .clone()
            .listen_to_windows(Arc::clone(&browser), windows),
    );
    Ok(Arc::new(BrowserProcess {
        closed,
        pid: child.pid(),
        child: Mutex::new(child),
        browser,
        handler: std::sync::Mutex::new(Some(handler)),
        watched_pages,
        listened_pages,
        _frame_watch: frame_watch,
        _windows: AbortOnDropHandle::new(windows),
    }))
}

pub fn chromium_command(
    binary: &std::path::Path,
    profile: &std::path::Path,
    no_sandbox: bool,
) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(binary);
    // The browser an agent drives is given the constructed environment,
    // never the gateway's own.
    swage_sandbox::construct_environment(&mut command, swage_sandbox::CommandPlacement::Host);
    command
        .arg("--headless=new")
        .arg(format!("--user-data-dir={}", profile.display()))
        .arg("--password-store=basic")
        .arg("--disable-gpu")
        // An alert pauses its renderer. Sharing one across embedded sites
        // would also pause unrelated conversations using the same site.
        .arg("--enable-features=DisableProcessReuse")
        .arg("--force-renderer-accessibility")
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        // Many sites keep a sign-in in a cookie that lasts for the browser's
        // session, which Chromium drops as it starts unless it is carrying on
        // from where it left off.
        .arg("--restore-last-session")
        .arg("about:blank")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if no_sandbox {
        command.arg("--no-sandbox");
    }
    command
}

/// Whether the browser the settings name, or one this machine has, is there
/// and can be started.
pub(crate) fn is_installed(configured: Option<&str>) -> bool {
    resolve_browser_binary(configured).is_ok_and(|binary| find_program(binary).is_some())
}

pub(crate) const NONE_FOUND: &str =
    "no Chromium binary found; set [tools.browser].binary_path or SWAGE_BROWSER_BIN";

fn resolve_browser_binary(configured: Option<&str>) -> Result<PathBuf, ToolError> {
    if let Some(path) = configured {
        return Ok(PathBuf::from(path));
    }
    if let Ok(path) = std::env::var("SWAGE_BROWSER_BIN") {
        return Ok(PathBuf::from(path));
    }
    for candidate in ["chromium", "google-chrome-stable", "chromium-browser"] {
        if let Some(path) = find_program(candidate) {
            return Ok(path);
        }
    }
    Err(ToolError::ExecutionFailed {
        name: "browser".to_string(),
        message: NONE_FOUND.to_string(),
    })
}

/// The last of what Chromium writes to its error output. The pipe is read
/// for as long as the browser runs, so a chatty browser never blocks on it,
/// and only the tail is kept: it is what a browser that fails to start says.
struct BrowserErrorOutput {
    tail: Arc<std::sync::Mutex<Vec<u8>>>,
    reader: Option<JoinHandle<()>>,
}

impl BrowserErrorOutput {
    const KEPT_BYTES: usize = 2048;

    fn drain(stderr: Option<tokio::process::ChildStderr>) -> Self {
        let tail = Arc::new(std::sync::Mutex::new(Vec::new()));
        let reader = stderr.map(|mut stderr| {
            let tail = Arc::clone(&tail);
            tokio::spawn(async move {
                use tokio::io::AsyncReadExt as _;
                let mut chunk = [0u8; 4096];
                while let Ok(read) = stderr.read(&mut chunk).await {
                    if read == 0 {
                        break;
                    }
                    let mut tail = tail.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    tail.extend_from_slice(&chunk[..read]);
                    let excess = tail.len().saturating_sub(Self::KEPT_BYTES);
                    tail.drain(..excess);
                }
            })
        });
        Self { tail, reader }
    }

    /// What the browser last wrote, once it has exited and its output has
    /// closed, or after a short wait for it to.
    async fn last_words(&mut self) -> String {
        if let Some(reader) = self.reader.take() {
            let _ = tokio::time::timeout(Duration::from_secs(1), reader).await;
        }
        let tail = self
            .tail
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        String::from_utf8_lossy(&tail).trim().to_string()
    }

    /// The browser's own words so far, without waiting for more.
    fn so_far(&self) -> String {
        let tail = self
            .tail
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        String::from_utf8_lossy(&tail).trim().to_string()
    }
}

/// A tool error reaches the model as its first line, so the browser's last
/// line goes on it; the whole of what it wrote goes to the gateway's log.
fn with_browser_words(message: String, words: &str) -> String {
    match words.lines().map(str::trim).rfind(|line| !line.is_empty()) {
        None => format!("{message}; it wrote nothing to its error output"),
        Some(last) => {
            warn!(output = %words, "{message}");
            format!("{message}; it last wrote: {last}")
        }
    }
}

/// Wait for the browser to speak over its pipe, or say why it did not.
async fn wait_for_devtools(
    devtools: &mut devtools_pipe::DevToolsPipe,
    child: &mut ChildProcessManager,
    error_output: &mut BrowserErrorOutput,
) -> Result<(), ToolError> {
    const START_TIMEOUT: Duration = Duration::from_secs(10);
    let failed = |message| {
        Err(ToolError::ExecutionFailed {
            name: "browser".to_string(),
            message,
        })
    };
    match tokio::time::timeout(START_TIMEOUT, devtools.ready()).await {
        Ok(Ok(())) => Ok(()),
        // The browser closed its end of the pipe: it is exiting.
        Ok(Err(pipe_error)) => {
            match tokio::time::timeout(START_TIMEOUT, child.wait_for_exit()).await {
                Ok(Ok(status)) => failed(with_browser_words(
                    format!("Chromium exited ({status}) before it could be driven"),
                    &error_output.last_words().await,
                )),
                _ => failed(with_browser_words(
                    format!("Chromium stopped answering before it could be driven ({pipe_error})"),
                    &error_output.so_far(),
                )),
            }
        }
        Err(_) => failed(with_browser_words(
            format!(
                "Chromium did not answer the gateway within {}s",
                START_TIMEOUT.as_secs()
            ),
            &error_output.so_far(),
        )),
    }
}

#[cfg(unix)]
async fn tighten_profile_permissions(profile: &std::path::Path) -> Result<(), ToolError> {
    use std::os::unix::fs::PermissionsExt as _;

    let permissions = std::fs::Permissions::from_mode(0o700);
    tokio::fs::set_permissions(profile, permissions)
        .await
        .map_err(|error| ToolError::ExecutionFailed {
            name: "browser".to_string(),
            message: format!(
                "failed to secure browser profile '{}': {error}",
                profile.display()
            ),
        })
}

#[cfg(not(unix))]
async fn tighten_profile_permissions(_profile: &std::path::Path) -> Result<(), ToolError> {
    Ok(())
}

/// Set the profile's own preference that pages are not preloaded. A page may
/// otherwise have Chromium fetch or run a link's destination before the link
/// is followed, in a request no hold here hears, and a click then opens the
/// answer without asking for the site. Chromium's switches that name
/// this (`--disable-blink-features=SpeculationRules`,
/// `--disable-features=SpeculationRules,Prerender2`) left pages doing it.
/// A page's `<link>` elements still fetch ahead, which the gateway refuses
/// for itself (`crate::fetched_ahead`); a click to any other site after one
/// is held as it would be without.
async fn fetch_nothing_ahead(profile: &std::path::Path) -> Result<(), ToolError> {
    /// Chromium's `NetworkPredictionOptions::kDisabled`.
    const NEVER: u64 = 2;
    let directory = profile.join("Default");
    let path = directory.join("Preferences");
    let written = async {
        // A file Chromium could not read either is one it starts afresh.
        let mut preferences = match tokio::fs::read(&path).await {
            Ok(text) => serde_json::from_slice(&text).unwrap_or_default(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                serde_json::Map::default()
            }
            Err(error) => return Err(error),
        };
        let network = preferences
            .entry("net")
            .or_insert_with(|| serde_json::json!({}));
        if network["network_prediction_options"] == NEVER {
            return Ok(());
        }
        if !network.is_object() {
            *network = serde_json::json!({});
        }
        network["network_prediction_options"] = NEVER.into();
        tokio::fs::create_dir_all(&directory).await?;
        let beside = directory.join("Preferences.swage");
        tokio::fs::write(&beside, serde_json::to_vec(&preferences)?).await?;
        tokio::fs::rename(&beside, &path).await
    }
    .await;
    written.map_err(|error: std::io::Error| ToolError::ExecutionFailed {
        name: "browser".to_string(),
        message: format!(
            "failed to set the browser profile's preferences at '{}': {error}",
            path.display()
        ),
    })
}

/// Delete the record of the tabs that were open when the browser last ran.
/// It starts as one carrying on from where it left off
/// (`chromium_command`), for the sake of its cookies, and would otherwise
/// open those tabs again: pages of nobody's, loaded with no hold on them.
async fn forget_open_tabs(profile: &std::path::Path) -> Result<(), ToolError> {
    let tabs = profile.join("Default").join("Sessions");
    match tokio::fs::remove_dir_all(&tabs).await {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(ToolError::ExecutionFailed {
                name: "browser".to_string(),
                message: format!(
                    "failed to clear the browser's last open tabs at '{}': {error}",
                    tabs.display()
                ),
            })
        }
        _ => Ok(()),
    }
}

async fn resolve_object(
    page: &Page,
    backend_node_id: BackendNodeId,
    tool_name: &str,
) -> Result<chromiumoxide::cdp::js_protocol::runtime::RemoteObjectId, ToolError> {
    page.execute(
        ResolveNodeParams::builder()
            .backend_node_id(backend_node_id)
            .build(),
    )
    .await
    .map_err(browser_error(
        tool_name,
        "that element is no longer on the page — call browser_snapshot for the current state",
    ))?
    .result
    .object
    .object_id
    .ok_or_else(|| ToolError::ExecutionFailed {
        name: tool_name.to_string(),
        message:
            "that element is no longer on the page — call browser_snapshot for the current state"
                .to_string(),
    })
}

async fn selector_for_backend_node(
    page: &Page,
    backend_node_id: BackendNodeId,
) -> Result<Option<String>, ToolError> {
    let object_id = resolve_object(page, backend_node_id, "browser").await?;
    let result = page.execute(
        CallFunctionOnParams::builder()
            .function_declaration(
                r#"function () {
                    if (this.id) return '#' + CSS.escape(this.id);
                    const parts = [];
                    for (let node = this; node && node.nodeType === Node.ELEMENT_NODE && node !== document.documentElement; node = node.parentElement) {
                        const siblings = Array.from(node.parentElement ? node.parentElement.children : []).filter(s => s.tagName === node.tagName);
                        const index = siblings.indexOf(node) + 1;
                        parts.unshift(node.tagName.toLowerCase() + (siblings.length > 1 ? `:nth-of-type(${index})` : ''));
                    }
                    return parts.join(' > ');
                }"#,
            )
            .object_id(object_id)
            .build()
            .expect("valid selector function"),
    )
    .await
    .map_err(browser_error(
        "browser",
        "failed to derive selector for masked browser field",
    ))?
    .result
    .result;
    let value = result.value.ok_or_else(|| ToolError::ExecutionFailed {
        name: "browser".to_string(),
        message: "masked browser field selector did not return a value".to_string(),
    })?;
    serde_json::from_value::<String>(value)
        .map(|selector| (!selector.is_empty()).then_some(selector))
        .map_err(|error| ToolError::ExecutionFailed {
            name: "browser".to_string(),
            message: format!("failed to decode masked field selector: {error}"),
        })
}

async fn backend_node_for_selector(
    page: &Page,
    selector: &str,
) -> Result<Option<BackendNodeId>, ToolError> {
    let document = page
        .execute(GetDocumentParams::builder().depth(0).pierce(true).build())
        .await
        .map_err(browser_error(
            "browser",
            "failed to read document for masked browser field",
        ))?
        .result
        .root;
    let node_id = page
        .execute(QuerySelectorParams::new(document.node_id, selector))
        .await
        .map_err(browser_error(
            "browser",
            "failed to resolve masked browser field selector",
        ))?
        .node_id;
    if *node_id.inner() == 0 {
        return Ok(None);
    }
    page.execute(DescribeNodeParams::builder().node_id(node_id).build())
        .await
        .map(|node| Some(node.node.backend_node_id))
        .map_err(browser_error(
            "browser",
            "failed to describe masked browser field",
        ))
}

async fn query_accessibility_tree(page: &Page) -> Result<Vec<AxNode>, ToolError> {
    let document = page
        .execute(GetDocumentParams::builder().depth(-1).pierce(true).build())
        .await
        .map_err(browser_error(
            "browser_snapshot",
            "failed to read document node",
        ))?
        .result
        .root;
    page.execute(
        QueryAxTreeParams::builder()
            .node_id(document.node_id)
            .build(),
    )
    .await
    .map(|response| response.result.nodes)
    .map_err(browser_error(
        "browser_snapshot",
        "failed to query accessibility tree",
    ))
}

#[derive(Debug, Deserialize)]
struct DomNodeSnapshot {
    role: String,
    name: String,
    raw_name: String,
    selector: String,
    state: Vec<String>,
}

async fn read_dom_snapshot(
    page: &Page,
    masked_selectors: &HashSet<String>,
) -> Result<Vec<DomNodeSnapshot>, ToolError> {
    let masked_selectors_json =
        serde_json::to_string(masked_selectors).map_err(|error| ToolError::ExecutionFailed {
            name: "browser_snapshot".to_string(),
            message: format!("failed to encode browser mask selectors: {error}"),
        })?;
    page
        .evaluate_function(
            r#"() => {
                const maskedSelectors = new Set(__MASKED_SELECTORS__);
                const cssPath = (el) => {
                    if (el.id) return '#' + CSS.escape(el.id);
                    const parts = [];
                    for (let node = el; node && node.nodeType === Node.ELEMENT_NODE && node !== document.documentElement; node = node.parentElement) {
                        const siblings = Array.from(node.parentElement ? node.parentElement.children : []).filter(s => s.tagName === node.tagName);
                        const index = siblings.indexOf(node) + 1;
                        parts.unshift(node.tagName.toLowerCase() + (siblings.length > 1 ? `:nth-of-type(${index})` : ''));
                    }
                    return parts.join(' > ');
                };
                const labelFor = (el) => {
                    const ariaLabel = el.getAttribute('aria-label');
                    if (ariaLabel) return [ariaLabel, ariaLabel];
                    if (el.id) {
                        const label = document.querySelector(`label[for="${CSS.escape(el.id)}"]`);
                        if (label) return [label.innerText, label.textContent];
                    }
                    const wrapping = el.closest('label');
                    if (wrapping) return [wrapping.innerText, wrapping.textContent];
                    if (el.innerText) return [el.innerText, el.textContent];
                    const label = el.getAttribute('aria-placeholder') || el.getAttribute('placeholder') || el.getAttribute('title') || el.getAttribute('alt') || el.getAttribute('name') || el.id || '';
                    return [label, label];
                };
                const roleFor = (el) => {
                    if (el.getAttribute('role')) return el.getAttribute('role');
                    const tag = el.tagName.toLowerCase();
                    if (tag === 'a') return 'link';
                    if (tag === 'button') return 'button';
                    if (tag === 'select') return 'combobox';
                    if (tag === 'textarea') return 'textbox';
                    if (tag === 'input') {
                        const type = (el.getAttribute('type') || 'text').toLowerCase();
                        if (type === 'checkbox') return 'checkbox';
                        if (type === 'radio') return 'radio';
                        if (type === 'submit' || type === 'button') return 'button';
                        return 'textbox';
                    }
                    if (/^h[1-6]$/.test(tag)) return 'heading';
                    return '';
                };
                return Array.from(document.querySelectorAll('h1,h2,h3,h4,h5,h6,a,button,input,textarea,select,[role],[tabindex]'))
                    .map(el => {
                        const role = roleFor(el);
                        const state = [];
                        const selector = cssPath(el);
                        const inputType = (el.getAttribute('type') || '').toLowerCase();
                        const maskValue = inputType === 'password' || maskedSelectors.has(selector);
                        if (el.disabled) state.push('disabled');
                        if (el.checked) state.push('checked');
                        if (el.required) state.push('required');
                        if (el.value && role === 'textbox') {
                            state.push(maskValue ? 'value="[masked]"' : `value="${el.value}"`);
                        }
                        const [name, raw_name] = labelFor(el);
                        return {role, name, raw_name, selector, state};
                    })
                    .filter(node => node.role);
            }"#
            .replace("__MASKED_SELECTORS__", &masked_selectors_json),
        )
        .await
        .map_err(browser_error("browser_snapshot", "failed to build DOM semantic fallback"))?
        .into_value()
        .map_err(|error| ToolError::ExecutionFailed {
            name: "browser_snapshot".to_string(),
            message: format!("failed to decode DOM semantic fallback: {error}"),
        })
}

fn render_dom_snapshot(
    nodes: Vec<DomNodeSnapshot>,
    url: &str,
    title: &str,
    snapshot_seq: u64,
    max_bytes: usize,
    secrets: &[String],
) -> RenderedSnapshot {
    let mut refs = HashMap::new();
    let mut lines = vec![
        format!("url: {url}"),
        format!("title: {title}"),
        format!("snapshot: {snapshot_seq}"),
        String::new(),
    ];
    for (index, mut node) in nodes.into_iter().enumerate() {
        if node.raw_name != node.name && mask_record_text(&mut node.raw_name, secrets) {
            // Rendering may have normalised a portion of a registered value.
            node.name = REDACTED_SECRET.to_owned();
        } else {
            mask_record_text(&mut node.name, secrets);
        }
        node.name = node.name.trim().to_owned();
        mask_record_text(&mut node.role, secrets);
        for state in &mut node.state {
            mask_record_text(state, secrets);
        }
        let reference = element_reference(snapshot_seq, index + 1);
        let state = if node.state.is_empty() {
            String::new()
        } else {
            format!(" [{}]", node.state.join(", "))
        };
        let mut line = format!(
            "- {} \"{}\"{} ref={}",
            node.role,
            node.name.replace('"', "\\\""),
            state,
            reference
        );
        mask_record_text(&mut line, secrets);
        lines.push(line);
        refs.insert(
            reference.clone(),
            RefEntry {
                reference,
                backend_node_id: BackendNodeId::new(0),
                selector: Some(node.selector),
                role: node.role,
                name: node.name,
            },
        );
    }
    let full = lines.join("\n");
    // Same over-budget contract as the accessibility renderer: one shared
    // tail truncation with its saved-snapshot marker, never a second
    // hand-maintained cut.
    let output = if full.len() > max_bytes {
        tail_truncate(&full, max_bytes)
    } else {
        full.clone()
    };
    RenderedSnapshot {
        full_output: (output.len() < full.len()).then_some(full),
        output,
        refs,
    }
}

pub(crate) fn parse_browser_url(raw: &str) -> Result<Url, ToolError> {
    crate::tool::url_fetch::parse_fetch_url(raw, "browser_navigate")
}

async fn current_url(page: &Page) -> Result<String, ToolError> {
    page.url()
        .await
        .map_err(browser_error(
            "browser_snapshot",
            "failed to read current URL",
        ))?
        .ok_or_else(|| ToolError::ExecutionFailed {
            name: "browser_snapshot".to_string(),
            message: "the current page has no URL".to_string(),
        })
}

async fn current_title(page: &Page) -> Result<String, ToolError> {
    page.evaluate("document.title")
        .await
        .map_err(browser_error(
            "browser_snapshot",
            "failed to read page title",
        ))?
        .into_value::<String>()
        .map_err(|error| ToolError::ExecutionFailed {
            name: "browser_snapshot".to_string(),
            message: format!("failed to decode page title: {error}"),
        })
}

/// Reject a reference the latest snapshot did not issue. A reference token
/// carries the snapshot that issued it, so a superseded token is named as
/// such — acting on it could land on a different element than the one the
/// caller saw — and anything else (a cleared table after navigation, a
/// malformed token) is reported as not-in-the-latest-snapshot.
fn stale_ref_error(tool_name: &str, reference: &str, current_seq: u64) -> ToolError {
    let message = match parse_reference_snapshot(reference) {
        Some(issued_seq) if issued_seq < current_seq => format!(
            "that reference is from snapshot {issued_seq}, which snapshot {current_seq} has \
             superseded — the page has changed and the element may no longer be what it was; \
             act on refs from the latest snapshot"
        ),
        _ => "that reference is not in the latest snapshot — the page has navigated or changed \
              since it was issued; use refs from the latest snapshot"
            .to_string(),
    };
    ToolError::InvalidParameters {
        name: tool_name.to_string(),
        message,
    }
}

fn browser_error(
    tool_name: &str,
    context: &'static str,
) -> impl Fn(chromiumoxide::error::CdpError) -> ToolError {
    let tool_name = tool_name.to_string();
    move |error| ToolError::ExecutionFailed {
        name: tool_name.clone(),
        message: if matches!(error, CdpError::Timeout) && tool_name != "browser" {
            result_definition::PAGE_UNRESPONSIVE.to_owned()
        } else {
            format!("{context}: {error}")
        },
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::chromium_command;

    pub(crate) mod sites {
        use std::sync::Arc;

        use swage_protocol::client::permission::PermissionPreset;
        use swage_tool::session_policy::{SessionPolicy, TurnAttendance, TurnCallPolicy};

        use std::time::Duration;

        use super::super::{
            BrowserConfig, BrowserHost, CallOnPage, Hop, SiteDecisions, SiteGate, SiteRefusal,
            SiteRequest, StoppedNavigation, host_of, refused_during,
        };

        /// A public address literal, so the address checks pass without a
        /// lookup.
        pub(crate) const PAGE: &str = "http://93.184.216.34/next";

        pub(crate) fn policy(
            preset: PermissionPreset,
            attendance: TurnAttendance,
        ) -> TurnCallPolicy {
            TurnCallPolicy {
                session: SessionPolicy {
                    preset,
                    ask_before_changes: false,
                    sandbox_enabled: true,
                    skip_questions: false,
                    allow_unanswered_unattended: false,
                },
                attendance,
                sandboxed: true,
            }
        }

        pub(crate) fn host(root: &std::path::Path) -> Arc<BrowserHost> {
            BrowserHost::new(BrowserConfig {
                binary_path: None,
                profile_root: root.join("profiles"),
                process_idle: std::time::Duration::from_secs(30),
            })
        }

        /// Decide one hop of `session`'s page while a call holds its sites
        /// under `policy`, answering with `outcome`: whether it went on, and
        /// how many questions it raised.
        pub(crate) async fn hop(
            browser: &BrowserHost,
            session: &str,
            policy: TurnCallPolicy,
            outcome: Result<(), String>,
        ) -> (bool, usize) {
            let (asker, mut requests) = tokio::sync::mpsc::unbounded_channel::<SiteRequest>();
            let _hold = browser.hold_sites(session, asker, false, policy);
            let decider = Hop {
                gate: Arc::new(std::sync::Mutex::new(SiteGate::default())),
                session_id: session.into(),
                authorities: Arc::clone(&browser.sites),
                registered_secrets: browser.registered_secrets.clone(),
                own_port: browser.own_port.clone(),
            };
            let answering = tokio::spawn(async move {
                let mut asked = 0;
                while let Some(request) = requests.recv().await {
                    asked += 1;
                    request.answer(outcome.clone());
                }
                asked
            });
            let went_on = decider.decide(PAGE).await.is_none();
            drop(_hold);
            drop(decider);
            (went_on, answering.await.unwrap())
        }

        #[tokio::test]
        async fn a_hop_with_a_secret_host_reaches_the_policy_with_masked_display_fields() {
            let root = tempfile::tempdir().unwrap();
            let browser = host(root.path());
            browser.registered_secrets.replace(vec!["184.216".into()]);
            let (asker, mut requests) = tokio::sync::mpsc::unbounded_channel();
            let _hold = browser.hold_sites(
                "session",
                asker,
                false,
                policy(PermissionPreset::Unrestricted, TurnAttendance::Attended),
            );
            let decider = Hop {
                gate: Arc::new(std::sync::Mutex::new(SiteGate::default())),
                session_id: "session".into(),
                authorities: Arc::clone(&browser.sites),
                registered_secrets: browser.registered_secrets.clone(),
                own_port: browser.own_port.clone(),
            };
            let hop = decider.decide(PAGE);
            tokio::pin!(hop);
            let request = tokio::select! {
                _ = &mut hop => panic!("the hop ended without consulting policy"),
                request = requests.recv() => request.unwrap(),
            };
            assert_eq!(request.host, "93.184.216.34");
            assert_eq!(request.url, PAGE);
            assert!(!request.reported_host.contains("184.216"));
            assert!(!request.reported_url.contains("184.216"));
            request.answer(Ok(()));
            assert!(hop.await.is_none());
        }

        /// The person opens what they choose, with nobody asked, and never
        /// the gateway.
        #[tokio::test]
        async fn the_person_opens_any_site_but_the_gateways_own_address() {
            let root = tempfile::tempdir().unwrap();
            let browser = host(root.path());
            browser.own_port.serve(4917);
            let decider = Hop {
                gate: Arc::new(std::sync::Mutex::new(SiteGate {
                    with_person: true,
                    ..Default::default()
                })),
                session_id: "session".into(),
                authorities: Arc::clone(&browser.sites),
                registered_secrets: browser.registered_secrets.clone(),
                own_port: browser.own_port.clone(),
            };
            assert!(decider.decide(PAGE).await.is_none());
            assert!(decider.decide("http://192.168.1.1/").await.is_none());
            assert!(
                decider
                    .decide("http://127.0.0.1:4917/settings")
                    .await
                    .is_some()
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn forgetting_a_site_answer_removes_its_cached_decisions() {
            use swage_protocol::client::question::{
                QuestionSubject, RememberedAnswer, RememberedFor,
            };
            use swage_storage::{ApprovalStore, SessionStore, SqliteStorage, Storage, TopicStore};
            use uuid::Uuid;

            let root = tempfile::tempdir().unwrap();
            let storage = Arc::new(SqliteStorage::in_memory().unwrap());
            let topic = storage.general_scope().await.unwrap();
            let first = storage
                .create_session(swage_storage::fixtures::new_session(topic.id))
                .await
                .unwrap()
                .id;
            let second = storage
                .create_session(swage_storage::fixtures::new_session(topic.id))
                .await
                .unwrap()
                .id;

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
            let browser = state.browser_runtime.host().await.unwrap();

            let workspace = policy(PermissionPreset::Workspace, TurnAttendance::Attended);
            let subject = QuestionSubject::Site {
                host: reqwest::Url::parse(PAGE)
                    .unwrap()
                    .host_str()
                    .unwrap()
                    .to_owned(),
            };
            let forget = |id: Uuid| {
                crate::question::forget_remembered_answer(
                    axum::extract::State(state.clone()),
                    crate::config_change::RouteCaller::default(),
                    axum::extract::Path(id),
                )
            };
            let remember = |remembered_for| {
                storage.remember_answer(
                    RememberedAnswer {
                        subject: subject.clone(),
                        remembered_for,
                        leaves_out: Vec::new(),
                    },
                    None,
                )
            };
            let scoped = remember(RememberedFor::Session { session_id: first })
                .await
                .unwrap();
            remember(RememberedFor::Session { session_id: second })
                .await
                .unwrap();
            for session_id in [first, second] {
                assert_eq!(
                    hop(&browser, &session_id.to_string(), workspace, Ok(())).await,
                    (true, 1)
                );
            }
            forget(scoped.id).await.unwrap();

            let first_name = first.to_string();
            let second_name = second.to_string();
            let idle = Hop {
                gate: Arc::new(std::sync::Mutex::new(SiteGate::default())),
                session_id: first_name.clone(),
                authorities: Arc::clone(&browser.sites),
                registered_secrets: browser.registered_secrets.clone(),
                own_port: browser.own_port.clone(),
            };
            assert!(
                idle.decide(PAGE).await.is_some(),
                "the page cannot reuse the forgotten site between calls"
            );
            assert_eq!(
                hop(&browser, &first_name, workspace, Err("refused".into())).await,
                (false, 1)
            );
            assert_eq!(
                hop(&browser, &second_name, workspace, Err("unused".into())).await,
                (true, 0)
            );

            let global = remember(RememberedFor::Everywhere).await.unwrap();
            assert_eq!(
                hop(&browser, &first_name, workspace, Ok(())).await,
                (true, 1)
            );
            forget(global.id).await.unwrap();

            // Each page must check its remaining stored answers again. The
            // independent session grant still covers the second page.
            for (session_id, session, expected) in
                [(first, first_name, false), (second, second_name, true)]
            {
                let answered = crate::question::SessionAnswers::load(&state, session_id)
                    .await
                    .cover(&subject);
                let outcome = answered
                    .then_some(())
                    .ok_or_else(|| "site needs an answer".into());
                assert_eq!(
                    hop(&browser, &session, workspace, outcome).await,
                    (expected, 1)
                );
            }
        }

        /// A site the settings let the browser open is still the run's to
        /// decide, which has it unless it waits for the person's yes. With no
        /// call to ask through, such a site is refused.
        #[tokio::test]
        async fn a_listed_site_opens_only_on_a_yes_though_the_settings_open_it() {
            let root = tempfile::tempdir().unwrap();
            let browser = host(root.path());
            let page = Hop {
                gate: Arc::new(std::sync::Mutex::new(SiteGate {
                    configured: vec!["bank.invalid".into(), "wiki.invalid".into()],
                    ..Default::default()
                })),
                session_id: "page".into(),
                authorities: Arc::clone(&browser.sites),
                registered_secrets: browser.registered_secrets.clone(),
                own_port: browser.own_port.clone(),
            };
            let (asker, mut requests) = tokio::sync::mpsc::unbounded_channel::<SiteRequest>();
            let hold = browser.install_site_decisions(
                "page",
                SiteDecisions::Ask {
                    asker,
                    fresh: false,
                    policy: policy(PermissionPreset::Workspace, TurnAttendance::Attended),
                    waiting: vec!["site:bank.invalid".parse().unwrap()],
                },
            );
            for address in ["https://bank.invalid/", "https://bank.invalid./login"] {
                let mut decided = std::pin::pin!(page.decide(address));
                let asked = tokio::select! {
                    _ = &mut decided => panic!("nobody was asked about {address}"),
                    asked = requests.recv() => asked.unwrap(),
                };
                assert_eq!(asked.host, "bank.invalid");
                asked.answer(Err("the person said no".into()));
                assert!(decided.await.is_some(), "{address}");
            }
            drop(hold);
            assert!(page.decide("https://bank.invalid/").await.is_some());
            assert!(page.decide("https://wiki.invalid/").await.is_none());
            browser.forget_sites_among(&["site:wiki.invalid".parse().unwrap()]);
            assert!(page.decide("https://wiki.invalid/").await.is_some());
        }

        #[tokio::test]
        async fn a_pending_site_decision_cannot_restore_a_forgotten_cache_entry() {
            let root = tempfile::tempdir().unwrap();
            let browser = host(root.path());
            let workspace = policy(PermissionPreset::Workspace, TurnAttendance::Attended);
            let (asker, mut requests) = tokio::sync::mpsc::unbounded_channel::<SiteRequest>();
            let hold = browser.hold_sites("page", asker, false, workspace);
            let decider = Hop {
                gate: Arc::new(std::sync::Mutex::new(SiteGate::default())),
                session_id: "page".into(),
                authorities: Arc::clone(&browser.sites),
                registered_secrets: browser.registered_secrets.clone(),
                own_port: browser.own_port.clone(),
            };
            let (result, ()) = tokio::join!(decider.decide(PAGE), async {
                let allowed = requests.recv().await.unwrap();
                browser.forget_site(&allowed.host, Some("page"));
                allowed.answer(Ok(()));
            });
            assert!(result.is_none(), "the request was already being decided");
            drop(hold);
            assert_eq!(
                hop(&browser, "page", workspace, Err("rechecked".into())).await,
                (false, 1)
            );
        }

        /// A site decided under one call policy is kept only while that
        /// policy holds: after a switch, the page's next hop there is decided
        /// again, and between calls a switched session's page opens nothing
        /// undecided.
        #[tokio::test]
        async fn a_site_decided_under_one_preset_is_decided_again_under_another() {
            let root = tempfile::tempdir().unwrap();
            let browser = host(root.path());
            let unrestricted = policy(PermissionPreset::Unrestricted, TurnAttendance::Attended);
            let workspace = policy(PermissionPreset::Workspace, TurnAttendance::Unattended);

            assert_eq!(hop(&browser, "page", unrestricted, Ok(())).await, (true, 1));
            assert_eq!(
                hop(&browser, "page", unrestricted, Err("unused".into())).await,
                (true, 0),
                "the same policy keeps the sites it decided"
            );
            assert_eq!(
                hop(&browser, "page", workspace, Err("refused".into())).await,
                (false, 1),
                "another policy decides the site again"
            );

            assert_eq!(hop(&browser, "page", unrestricted, Ok(())).await, (true, 1));
            browser.forget_sites("page");
            let idle = Hop {
                gate: Arc::new(std::sync::Mutex::new(SiteGate::default())),
                session_id: "page".into(),
                authorities: Arc::clone(&browser.sites),
                registered_secrets: browser.registered_secrets.clone(),
                own_port: browser.own_port.clone(),
            };
            assert!(
                idle.decide(PAGE).await.is_some(),
                "with no call running, a forgotten site is refused"
            );
        }
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_fresh_hold_keeps_the_site_its_page_shows_until_the_page_leaves() {
            let root = tempfile::tempdir().unwrap();
            let browser = host(root.path());
            let unrestricted = policy(PermissionPreset::Unrestricted, TurnAttendance::Attended);
            let shown = host_of(PAGE).unwrap();
            let idle = Hop {
                gate: Arc::new(std::sync::Mutex::new(SiteGate::default())),
                session_id: "page".into(),
                authorities: Arc::clone(&browser.sites),
                registered_secrets: browser.registered_secrets.clone(),
                own_port: browser.own_port.clone(),
            };
            assert_eq!(hop(&browser, "page", unrestricted, Ok(())).await, (true, 1));

            let (asker, _requests) = tokio::sync::mpsc::unbounded_channel();
            drop(browser.hold_sites("page", asker, true, unrestricted));
            assert!(
                idle.decide(PAGE).await.is_some(),
                "a fresh hold decides every site again"
            );

            assert_eq!(hop(&browser, "page", unrestricted, Ok(())).await, (true, 1));
            let (asker, _requests) = tokio::sync::mpsc::unbounded_channel();
            let mut hold = browser.hold_sites("page", asker, true, unrestricted);
            hold.keep(&shown);
            drop(hold);
            assert!(
                idle.decide(PAGE).await.is_none(),
                "a page kept after its navigation is still allowed its own site"
            );

            let (asker, _requests) = tokio::sync::mpsc::unbounded_channel();
            let mut hold = browser.hold_sites("page", asker, true, unrestricted);
            hold.keep(&shown);
            hold.left_kept(Some("elsewhere.example"));
            drop(hold);
            assert!(
                idle.decide(PAGE).await.is_some(),
                "a page that left its site has it decided again"
            );

            let workspace = policy(PermissionPreset::Workspace, TurnAttendance::Attended);
            assert_eq!(hop(&browser, "page", unrestricted, Ok(())).await, (true, 1));
            let (asker, _requests) = tokio::sync::mpsc::unbounded_channel();
            let mut hold = browser.hold_sites("page", asker, true, workspace);
            hold.keep(&shown);
            drop(hold);
            assert!(
                idle.decide(PAGE).await.is_some(),
                "a site decided under another policy is not kept"
            );
        }

        #[test]
        fn a_retried_refusal_is_kept_once_and_the_untold_ones_are_bounded() {
            let mut gate = SiteGate::default();
            let refused = |host: &str, call| StoppedNavigation {
                url: format!("http://{host}/"),
                host: host.into(),
                refusal: SiteRefusal::NoDecision,
                frame: false,
                opened_by_call: false,
                call,
            };
            for _ in 0..50 {
                gate.record_refusal(refused("retry.example", None));
            }
            assert_eq!(gate.stopped.len(), 1, "a retried refusal is kept once");
            for host in 0..50 {
                gate.record_refusal(refused(&format!("site{host}.example"), None));
            }
            assert_eq!(gate.stopped.len(), super::super::UNTOLD_REFUSALS);

            gate.running = Some(7);
            gate.record_refusal(refused("own.example", Some(7)));
            assert!(gate.has_refusal(7), "the running call's refusal is kept");
            gate.record_refusal(refused("second.example", Some(7)));
            assert_eq!(gate.stopped.len(), super::super::UNTOLD_REFUSALS + 1);
            assert_eq!(gate.take_refusal(Some(7)).unwrap().host, "own.example");
            assert_eq!(gate.stopped.len(), super::super::UNTOLD_REFUSALS);
            assert_eq!(gate.stopped[0].host, "retry.example");
        }

        #[test]
        fn frames_refused_in_pages_two_calls_opened_fail_neither_and_are_both_told() {
            let mut gate = SiteGate::default();
            for call in [1, 2] {
                gate.running = Some(call);
                gate.record_refusal(StoppedNavigation {
                    url: "http://frame.example/".into(),
                    host: "frame.example".into(),
                    refusal: SiteRefusal::Cancelled,
                    frame: true,
                    opened_by_call: true,
                    call: Some(call),
                });
                assert!(gate.take_refusal(Some(call)).is_none());
            }
            assert_eq!(gate.stopped.len(), 2);
        }

        #[tokio::test]
        async fn a_refusal_is_told_to_its_own_call_and_noted_to_any_other() {
            let gate = Arc::new(std::sync::Mutex::new(SiteGate::default()));
            let refused = |host: &str, call| StoppedNavigation {
                url: format!("http://{host}/"),
                host: host.into(),
                refusal: SiteRefusal::Unanswered,
                frame: false,
                opened_by_call: false,
                call,
            };
            let earlier = CallOnPage::begin(&gate, None);
            let earlier_call = earlier.call;
            drop(earlier);
            let current = CallOnPage::begin(&gate, None);

            let waiting = tokio::spawn({
                let gate = Arc::clone(&gate);
                let call = current.call;
                async move { refused_during(&gate, call).await }
            });
            {
                let mut locked = gate.lock().unwrap();
                locked
                    .stopped
                    .push(refused("earlier.example", Some(earlier_call)));
                locked.refused.notify_waiters();
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(
                !waiting.is_finished(),
                "an earlier call's refusal does not end this call's wait"
            );
            {
                let mut locked = gate.lock().unwrap();
                locked
                    .stopped
                    .push(refused("current.example", Some(current.call)));
                locked.refused.notify_waiters();
            }
            tokio::time::timeout(Duration::from_secs(1), waiting)
                .await
                .expect("the call's own refusal ends its wait")
                .unwrap();

            let own = gate
                .lock()
                .unwrap()
                .take_refusal(Some(current.call))
                .expect("the call's own refusal");
            assert_eq!(own.call, Some(current.call));
            let error = swage_agent::agent::format_tool_error_for_model(
                &own.into_error("browser_navigate", super::super::PagePlace::Stayed, &[])
                    .after_execution(),
            );
            assert!(
                error.contains("nobody answered whether the browser may open current.example"),
                "{error}"
            );
            assert!(!error.contains("earlier.example"), "{error}");
            let locked = gate.lock().unwrap();
            assert_eq!(locked.stopped.len(), 1);
            assert_eq!(locked.stopped[0].call, Some(earlier_call));
            drop(locked);
            drop(current);
            assert_eq!(gate.lock().unwrap().running, None);
        }
    }

    /// A snapshot of one document whose nodes are named `names`, with the
    /// node indexes in `read` having their own documents in the snapshot.
    fn snapshot(
        names: &[&str],
        read: &[i64],
        strings: &[&str],
    ) -> chromiumoxide::cdp::browser_protocol::dom_snapshot::CaptureSnapshotReturns {
        let mut table: Vec<String> = strings.iter().map(|text| text.to_string()).collect();
        let names: Vec<usize> = names
            .iter()
            .map(|name| {
                table.push(name.to_string());
                table.len() - 1
            })
            .collect();
        serde_json::from_value(serde_json::json!({
            "documents": [{
                "documentURL": 0, "title": 0, "baseURL": 0, "contentLanguage": 0,
                "encodingName": 0, "publicId": 0, "systemId": 0, "frameId": 0,
                "nodes": {
                    "nodeName": names,
                    "contentDocumentIndex": {"index": read, "value": read},
                },
                "layout": {"nodeIndex": [], "styles": [], "bounds": [], "text": [],
                    "stackingContexts": {"index": []}},
                "textBoxes": {"layoutIndex": [], "bounds": [], "start": [], "length": []},
            }],
            "strings": table,
        }))
        .expect("snapshot shape")
    }

    #[test]
    fn page_timeouts_offer_the_controls_that_close_a_stuck_page() {
        for tool in ["browser_navigate", "browser_snapshot", "browser_act"] {
            let error = super::browser_error(tool, "failed")(super::CdpError::Timeout);
            let shown = swage_agent::agent::format_tool_error_for_model(&error);
            assert!(shown.contains("Open its browser"), "{shown}");
            assert!(shown.contains("Close without finishing"), "{shown}");
            assert!(shown.contains("browser_navigate"), "{shown}");
        }
    }

    #[tokio::test]
    async fn recovery_controls_survive_reporting_the_answered_window() {
        for open in [true, false] {
            let shown = |error| {
                swage_agent::agent::format_tool_error_for_model(&super::after_box_answer(
                    error,
                    Some(open),
                ))
            };
            let timeout = shown(super::browser_error("browser_snapshot", "failed")(
                super::CdpError::Timeout,
            ));
            for control in [
                "Open its browser",
                "Close without finishing",
                "browser_navigate",
            ] {
                assert!(timeout.contains(control), "{timeout}");
            }
            let url = url::Url::parse("http://127.0.0.1/").unwrap();
            let refusal = super::check_destination(&url, "browser_navigate")
                .await
                .unwrap_err();
            let private = shown(super::cannot_answer(refusal));
            for control in [
                "browser_hand_over",
                "allow_hosts",
                "[tools.browser]",
                "config.toml",
            ] {
                assert!(private.contains(control), "{private}");
            }
        }
    }

    #[test]
    fn browser_addresses_mask_plain_and_encoded_secrets_as_whole_values() {
        let secrets = vec!["fixture pass/word".into(), "fixture".into()];
        for raw in [
            "https://example.test/?token=fixture%20pass%2Fword",
            "https://example.test/?token=fixture+pass%2Fword",
        ] {
            let mut address = raw.to_owned();
            super::mask_record_text(&mut address, &secrets);
            assert_eq!(address, swage_core::REDACTED_SECRET);
        }
        let mut address = "https://example.test/?token=fixture".to_owned();
        super::mask_record_text(&mut address, &secrets);
        assert_eq!(address, "https://example.test/?token=[REDACTED_SECRET]");
    }

    #[test]
    fn browser_page_text_masks_form_encoding_nesting_and_json() {
        let secrets = vec![
            r#"{"user":"fixture","pass":"password"}"#.into(),
            "fixture pass/word".into(),
        ];
        for text in [
            r#"{ "user": "fixture", "pass": "password" }"#,
            r#"{"user":"fixture","pass":"password"}"#,
            "shown as fixture+pass%2Fword",
            "https://example.test/?continue=%2F%3Fx%3Dfixture%2520pass%252Fword",
            "%7B%20%22user%22%3A%22fixture%22%2C%20%22pass%22%3A%22password%22%7D",
        ] {
            let mut visible = text.to_owned();
            assert!(super::mask_record_text(&mut visible, &secrets), "{text}");
            assert!(visible.contains(swage_core::REDACTED_SECRET), "{visible}");
        }
    }

    #[test]
    fn masked_navigation_notes_offer_only_destinations_they_can_name() {
        use super::{SiteRefusal, StoppedNavigation};

        let note = |url: &str, secrets: &[String], refusal| {
            StoppedNavigation {
                url: url.into(),
                host: "example.test".into(),
                refusal,
                frame: false,
                opened_by_call: false,
                call: None,
            }
            .note(secrets)
        };
        let url = "https://example.test/?token=fixture+password";
        for (refusal, reason) in [
            (
                SiteRefusal::NoDecision,
                "after the last action had finished",
            ),
            (SiteRefusal::Unanswered, "nobody answered"),
        ] {
            let clear = note(url, &[], refusal.clone());
            assert!(clear.contains(url), "{clear}");
            let masked = note(url, &["fixture password".into()], refusal.clone());
            assert!(
                masked.contains(reason) && masked.contains("a page on it"),
                "{masked}"
            );
            assert!(
                !masked.contains("token") && !masked.contains("REDACTED"),
                "{masked}"
            );
            let hidden = note(url, &["example".into()], refusal);
            assert!(
                !hidden.contains("example.test") && !hidden.contains("browser_navigate"),
                "{hidden}"
            );
            assert!(hidden.contains("stayed here"), "{hidden}");
        }
    }

    #[test]
    fn a_site_that_waits_for_a_yes_is_told_as_waiting_and_where_the_page_is() {
        use super::{PagePlace, SiteRefusal, StoppedNavigation};

        let told = swage_tool::question::QuestionError::Waiting.to_string();
        let error = StoppedNavigation {
            url: "https://example.test/".into(),
            host: "example.test".into(),
            refusal: SiteRefusal::Waiting(told.clone()),
            frame: false,
            opened_by_call: false,
            call: Some(1),
        }
        .into_error("browser_navigate", PagePlace::Stayed, &[]);
        assert_eq!(
            swage_agent::agent::format_tool_error_for_model(&error),
            format!("{told}; the page stayed where it was.")
        );
    }

    /// The no is the person's, so the model hears which site it was to, in
    /// the page or in a box over it, and is offered no way to ask again. A
    /// stored secret in the site's name stays out of it.
    #[test]
    fn a_site_the_person_said_no_to_is_told_as_their_no() {
        use super::{PagePlace, SiteRefusal, StoppedNavigation};
        use swage_core::ToolError;

        for frame in [false, true] {
            let stopped = || StoppedNavigation {
                url: "https://fixture.example.test/".into(),
                host: "fixture.example.test".into(),
                refusal: SiteRefusal::Declined,
                frame,
                opened_by_call: false,
                call: Some(1),
            };
            let error = |secrets: &[String]| {
                stopped().into_error("browser_act", PagePlace::Stayed, secrets)
            };
            let in_a_box = super::cannot_answer(error(&[]));
            let answered = super::after_box_answer(error(&[]), Some(true));
            for error in [&error(&[]), &in_a_box, &answered] {
                assert!(
                    matches!(error.cause(), ToolError::Declined { .. }),
                    "{error:?}"
                );
                let told = swage_agent::agent::format_tool_error_for_model(error);
                assert!(told.contains("fixture.example.test"), "{told}");
            }
            assert_ne!(in_a_box.to_string(), error(&[]).to_string());

            let note = stopped().note(&[]);
            assert!(note.contains("fixture.example.test"), "{note}");
            assert!(!note.contains("browser_navigate"), "{note}");

            let secret = ["fixture".to_owned()];
            for told in [error(&secret).to_string(), stopped().note(&secret)] {
                assert!(!told.contains("fixture"), "{told}");
            }
        }
    }

    #[test]
    fn dom_fallback_masks_labels_before_trimming_and_after_adding_quotes() {
        let node = |name: &str, raw_name: &str| super::DomNodeSnapshot {
            role: "button".into(),
            name: name.into(),
            raw_name: raw_name.into(),
            selector: "button".into(),
            state: vec![],
        };
        let rendered = super::render_dom_snapshot(
            vec![
                node("space secret", "space secret "),
                node("quoted secret", "quoted secret"),
            ],
            "https://example.test/",
            "test",
            1,
            40,
            &["space secret ".into(), r#""quoted secret""#.into()],
        );
        let full = rendered.full_output.expect("the uncut snapshot");
        for leaked in ["space secret", "quoted secret"] {
            assert!(!full.contains(leaked), "{full}");
            assert!(!rendered.output.contains(leaked), "{}", rendered.output);
        }
        assert_eq!(rendered.refs.len(), 2);
    }

    #[test]
    fn screenshots_check_registered_values_and_guard_unreadable_frames_after_typing() {
        let secrets = [
            "REGISTERED-SECRET-123".to_string(),
            "fixture pass/word".to_string(),
        ];
        for text in [
            "x REGISTERED-SECRET-123 y",
            "fixture+pass%2Fword",
            "fixture%2520pass%252Fword",
        ] {
            let visible_secret = snapshot(&["HTML", "INPUT"], &[], &["", text]);
            for typed_secret in [false, true] {
                assert!(
                    super::snapshot_may_hold(&visible_secret, &secrets, typed_secret),
                    "{text}"
                );
            }
        }
        let readable_frame = snapshot(&["HTML", "IFRAME"], &[1], &[""]);
        assert!(!super::snapshot_may_hold(&readable_frame, &secrets, true));

        for frame in ["IFRAME", "FRAME", "OBJECT", "EMBED", "FENCEDFRAME"] {
            let unreadable_frame = snapshot(&["HTML", frame], &[], &[""]);
            assert!(
                !super::snapshot_may_hold(&unreadable_frame, &secrets, false),
                "an unrelated registered secret cannot reach an unread {frame} through browser typing"
            );
            assert!(
                super::snapshot_may_hold(&unreadable_frame, &secrets, true),
                "a typed secret can reach an unread {frame}"
            );
        }
    }

    fn launch_test_turn(host: std::sync::Arc<super::BrowserHost>) -> super::BrowserTurn {
        super::BrowserTurn::new(
            host,
            "launch-test".into(),
            &swage_config::BrowserToolConfig {
                allow_hosts: vec!["fixture.invalid".into()],
                ..Default::default()
            },
        )
    }

    #[tokio::test]
    async fn a_profile_that_exists_keeps_its_other_preferences() {
        let profile = tempfile::tempdir().unwrap();
        let path = profile.path().join("Default/Preferences");
        let kept = || -> serde_json::Value {
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap()
        };
        super::fetch_nothing_ahead(profile.path()).await.unwrap();
        assert_eq!(
            kept(),
            serde_json::json!({"net": {"network_prediction_options": 2}})
        );
        std::fs::write(&path, r#"{"net": {"a": 1}, "b": [2]}"#).unwrap();
        super::fetch_nothing_ahead(profile.path()).await.unwrap();
        assert_eq!(
            kept(),
            serde_json::json!({"net": {"a": 1, "network_prediction_options": 2}, "b": [2]})
        );
    }

    #[tokio::test]
    async fn the_tabs_last_open_are_forgotten_and_the_cookies_kept() {
        let profile = tempfile::tempdir().unwrap();
        super::forget_open_tabs(profile.path()).await.unwrap();

        let tabs = profile.path().join("Default/Sessions");
        let cookies = profile.path().join("Default/Cookies");
        std::fs::create_dir_all(&tabs).unwrap();
        std::fs::write(tabs.join("Session_1"), "tabs").unwrap();
        std::fs::write(&cookies, "cookies").unwrap();
        super::forget_open_tabs(profile.path()).await.unwrap();
        assert!(!tabs.exists());
        assert!(cookies.exists());
    }

    #[tokio::test]
    async fn failed_browser_launch_explains_recovery() {
        let root = tempfile::tempdir().expect("temporary browser root");
        let config = super::BrowserConfig {
            binary_path: Some(root.path().join("missing-chromium").display().to_string()),
            profile_root: root.path().join("profiles"),
            process_idle: std::time::Duration::from_secs(30),
        };
        let host = super::BrowserHost::new(config);
        let error = launch_test_turn(host)
            .navigate("http://fixture.invalid/")
            .await
            .expect_err("missing binary cannot launch");
        let message = error.to_string();
        assert!(
            message.contains("failed to start Chromium"),
            "unexpected failure: {message}"
        );
        assert!(
            message.contains("retry after the previous browser exits, or restart the gateway"),
            "launch failure has no recovery advice: {message}"
        );
    }

    fn browser_fixture(name: &str) -> std::path::PathBuf {
        std::path::Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/browser"
        ))
        .join(name)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn browser_startup_reports_a_child_exit_and_its_error() {
        let root = tempfile::tempdir().expect("temporary browser root");
        let browser = browser_fixture("sandbox-exit.sh");
        let config = super::BrowserConfig {
            binary_path: Some(browser.display().to_string()),
            profile_root: root.path().join("profiles"),
            process_idle: std::time::Duration::from_secs(30),
        };
        let turn = launch_test_turn(super::BrowserHost::new(config));
        let error = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            turn.navigate("http://fixture.invalid/"),
        )
        .await
        .expect("browser launch reports the exit")
        .expect_err("a browser that exits cannot launch");
        let message = error.to_string();
        assert!(
            message.contains("Chromium exited (exit status: 1)")
                && message.contains("FATAL: No usable sandbox!"),
            "{message}"
        );
    }

    /// The browser is started in the constructed environment: a variable
    /// of the gateway's own that nothing names does not reach it.
    #[tokio::test]
    async fn the_browser_is_started_without_the_gateways_environment() {
        const MARKER: &str = "SWAGE_TEST_BROWSER_ENVIRONMENT";
        if std::env::var_os(MARKER).is_none() {
            // Give the test's copy of the gateway a marker without mutating
            // the environment of other tests in the same process.
            let output = tokio::time::timeout(
                std::time::Duration::from_secs(30),
                tokio::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "browser::tests::the_browser_is_started_without_the_gateways_environment",
                    ])
                    .args(["--nocapture", "--test-threads=1"])
                    .env_clear()
                    .env("PATH", "/usr/bin:/bin")
                    .env(MARKER, "kept-out")
                    .kill_on_drop(true)
                    .output(),
            )
            .await
            .expect("browser environment probe completes")
            .unwrap();
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let browser = browser_fixture("print-environment.sh");
        let output = chromium_command(&browser, dir.path(), false)
            .stdout(std::process::Stdio::piped())
            .output()
            .await
            .unwrap();
        assert!(output.status.success());
        let environment = String::from_utf8(output.stdout).unwrap();
        assert!(
            !environment.lines().any(|line| line.starts_with(MARKER)),
            "{environment}"
        );
        assert!(
            environment.lines().any(|line| line.starts_with("PATH=")),
            "{environment}"
        );
    }

    #[test]
    fn chromium_is_started_with_no_desktop_keyring_and_no_debugging_port() {
        let command = chromium_command(
            std::path::Path::new("/usr/bin/chromium"),
            std::path::Path::new("/test/profile"),
            false,
        );
        let arguments = command
            .as_std()
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();

        assert!(
            arguments
                .iter()
                .any(|argument| argument == "--password-store=basic")
        );
        // A port would let any program on the machine drive the browser.
        assert!(
            !arguments
                .iter()
                .any(|argument| argument.starts_with("--remote-debugging-port")),
            "{arguments:?}"
        );
    }
}
