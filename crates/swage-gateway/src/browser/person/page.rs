//! One page while the person uses it: what it shows them, and what they do
//! on it.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, MutexGuard};
use std::time::{Duration, Instant};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use chromiumoxide::Page;
use chromiumoxide::cdp::browser_protocol::accessibility::{
    AxNode, EnableParams as EnableAccessibilityParams, GetFullAxTreeParams,
};
use chromiumoxide::cdp::browser_protocol::dom::BackendNodeId;
use chromiumoxide::cdp::browser_protocol::emulation::{
    SetDeviceMetricsOverrideParams, SetFocusEmulationEnabledParams,
};
use chromiumoxide::cdp::browser_protocol::input::{
    DispatchMouseEventParams, DispatchMouseEventType, MouseButton,
};
use chromiumoxide::cdp::browser_protocol::network::LoaderId;
use chromiumoxide::cdp::browser_protocol::page::{
    CaptureScreenshotFormat, CaptureScreenshotParams, EventFrameNavigated, Frame,
    GetFrameTreeParams, GetLayoutMetricsParams, GetNavigationHistoryParams, NavigateParams,
    NavigateToHistoryEntryParams, ReloadParams,
};
use chromiumoxide::cdp::browser_protocol::target::TargetId;
use chromiumoxide::error::CdpError;
use chromiumoxide::keys::KeyDefinition;
use futures::StreamExt;
use reqwest::Url;
use swage_protocol::client::browser_page::{
    BrowserPageInput, BrowserPageInputResponse, BrowserPagePicture, BrowserPageSummary,
    BrowserPageView, BrowserPointerPhase,
};
use tokio::sync::{Mutex, Notify, OwnedMutexGuard, oneshot};
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use tracing::debug;
use uuid::Uuid;

use super::super::message_box::MessageBoxes;
use super::super::render::{RefEntry, ax_value_string};
use super::super::session_pages::PageUse;
use super::super::{BrowserProcess, OwnPort, PageSession, SiteGate, destination_of};
use super::PersonPageError;
use super::reading::{self, Act, CursorField, FieldKind, FieldPart, Next, Reading};
use super::typing::{self, Modifiers, Stroke, Typed, holds_one_of, may_hold_one_of};

/// How long a view waits for the page to change before it is answered with
/// the page as it was.
const VIEW_WAIT: Duration = Duration::from_secs(20);
/// How soon a page is looked at again while the person is doing something on
/// it, and while they are not.
const LOOK_AGAIN_AT_ONCE: Duration = Duration::from_millis(120);
const LOOK_AGAIN: Duration = Duration::from_millis(600);
/// How long after an input the page is watched closely.
const CLOSE_WATCH: Duration = Duration::from_secs(3);
/// How long the DevTools client has to give a page's address.
const ADDRESS_WAIT: Duration = Duration::from_secs(2);
/// How long a page has to draw itself, and to take one input.
const ANSWER_WAIT: Duration = Duration::from_secs(5);
/// How long after a page did not take its setting-up it is tried again.
const SET_UP_AGAIN: Duration = Duration::from_secs(2);
/// How long a page has to be made the agent's again.
const HAND_BACK_WAIT: Duration = Duration::from_secs(20);
/// The most messages answered for the person as their page closes.
const MOST_ANSWERED: usize = 5;
/// How long each request for a picture has, within [`ANSWER_WAIT`]. The
/// browser never answers one that a page left for another address part-way
/// through, and answers the next as usual.
/// Each leaves the page at the scale of a picture until it is answered, so the
/// page is given its own size again between them ([`PersonPage::draw`]).
const DRAW_WAITS: [Duration; 3] = [
    Duration::from_millis(600),
    Duration::from_millis(1500),
    Duration::from_millis(2500),
];
/// How long a size set between two requests for a picture is waited for.
const SIZE_WAIT: Duration = Duration::from_millis(50);
/// How long a page has to take its own scale back after a picture. One that is
/// busy for longer than this may lose a touch.
const SCALE_WAIT: Duration = Duration::from_secs(2);
/// The size the browser gives every page an agent uses, which it has again
/// when it is handed back.
const AGENTS_SIZE: Size = Size {
    width: 800,
    height: 600,
    scale: 1.0,
};

/// The room a page lays itself out in.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(in super::super) struct Size {
    width: u32,
    height: u32,
    scale: f64,
}

impl Default for Size {
    fn default() -> Self {
        AGENTS_SIZE
    }
}

impl Size {
    /// The room the person's client has, within what a page can use and a
    /// picture of it is worth sending.
    fn within_reason(width: u32, height: u32, scale: f64) -> Self {
        Self {
            width: width.clamp(280, 1920),
            height: height.clamp(280, 1600),
            scale: scale.clamp(1.0, 2.0),
        }
    }
}

/// A page the person is using themselves. No agent's call reaches it until
/// it is handed back. Of what they type on it only passwords and codes are
/// kept past that, in memory, to keep them out of what the agent is shown of
/// the page.
pub(crate) struct PersonPage {
    pub(super) id: Uuid,
    pub(super) page_id: Uuid,
    pub(super) session_id: Option<Uuid>,
    opened_at: chrono::DateTime<chrono::Utc>,
    opened: Instant,
    process: Arc<BrowserProcess>,
    own_port: OwnPort,
    /// The slot the page came from, and goes back to.
    slot: PageUse,
    page: Page,
    /// The message boxes of the page and of the windows it has opened.
    boxes: Arc<MessageBoxes>,
    gate: Arc<std::sync::Mutex<SiteGate>>,
    /// What the agent's calls use of the page, until it is handed back.
    session: Mutex<Option<PageSession>>,
    /// Answers the agent started before handing the page over.
    replies: std::collections::HashMap<u32, String>,
    /// Held while inputs are carried out, so that two requests' never mix.
    acting: Arc<Mutex<()>>,
    /// Held while the browser draws a page, sets its size or takes a pointer
    /// to it. The browser gives a page another scale while it draws it, and
    /// then puts back the size the page had. A pointer that came meanwhile
    /// would miss, and a size set meanwhile would be undone.
    /// Shared across handovers so even the last picture of a previous
    /// visit restores the size in use when Chromium finally answers.
    drawing: Arc<Mutex<Size>>,
    now: std::sync::Mutex<Now>,
    changed: Notify,
    closed: CancellationToken,
}

/// How the page stands.
struct Now {
    /// The windows the page has opened, newest last, which is on top.
    popups: Vec<Window>,
    /// The windows that were closed here and that the browser still lists.
    closed: Vec<TargetId>,
    /// The page's own setting-up, for as long as that takes.
    setting_up: Option<AbortOnDropHandle<()>>,
    /// The address being opened.
    opening: Option<AbortOnDropHandle<()>>,
    /// That address, until the page has gone there or has failed to.
    going_to: Option<Url>,
    typed: Typed,
    /// Where the person was typing, for as long as they do nothing else that
    /// could move the cursor.
    typing_in: Option<TypingIn>,
    /// Where the pointer's button is down.
    pressed: Option<Pressed>,
    /// A key that went down as the page showed a message, and comes up once
    /// that is answered.
    key_down: Option<KeyDown>,
    title: String,
    site: Option<String>,
    problem: Option<String>,
    last_input: Instant,
    last_view: Instant,
}

/// A window the page has opened.
struct Window {
    page: Page,
    /// Goes on until it has been set up, whoever asked for it to be.
    _setting_up: AbortOnDropHandle<()>,
}

/// The field that typing goes to.
#[derive(Clone)]
struct TypingIn {
    window: TargetId,
    field: FieldPart,
    /// The fields that one code goes on in, once this one is full.
    then: Vec<FieldPart>,
    /// Whether something was taken out of the field since. A page may then
    /// put the cursor back in an earlier box of the same code.
    rubbed_out: bool,
}

impl TypingIn {
    /// `named`, or the field with the cursor, which `cursor` tells of.
    fn new(page: &Page, cursor: &CursorField, named: Option<&str>) -> Option<Self> {
        let (field, then) = match (cursor.parts.split_first(), named) {
            (Some((field, then)), None) => (field.clone(), then.to_vec()),
            (Some((field, then)), Some(named)) if field.reference == named => {
                (field.clone(), then.to_vec())
            }
            (_, Some(named)) => (
                FieldPart {
                    reference: named.to_owned(),
                    room: None,
                },
                Vec::new(),
            ),
            (None, None) => return None,
        };
        Some(Self {
            window: page.target_id().clone(),
            field,
            then,
            rubbed_out: false,
        })
    }

    /// Whether `field` is this one or one the same code goes on in.
    fn goes_on_in(&self, field: &FieldPart) -> bool {
        std::iter::once(&self.field)
            .chain(&self.then)
            .any(|part| part.reference == field.reference)
    }

    /// The field that comes next, where this one has no room left.
    fn next(&self) -> Option<&FieldPart> {
        self.then.first().filter(|_| self.field.room == Some(0))
    }

    fn go_on(&mut self) {
        if !self.then.is_empty() {
            self.field = self.then.remove(0);
        }
    }

    /// `length` more characters are in the field.
    fn took(&mut self, length: usize) {
        if let Some(room) = &mut self.field.room {
            *room = room.saturating_sub(length);
        }
    }
}

/// Text on its way to a page.
#[derive(Clone, Copy)]
struct Text<'a> {
    text: &'a str,
    /// The field it is for, where that was named. Any other goes where the
    /// cursor is.
    into: Option<&'a str>,
    /// Whether it replaces what is in the fields it goes in.
    replacing: bool,
}

/// A key on its way down and up again on a page.
struct KeyDown {
    page: Page,
    pressing: tokio::task::JoinHandle<Result<(), CdpError>>,
}

/// The button held down on a page, which has to be let go there.
#[derive(Clone)]
struct Pressed {
    page: Page,
    x: f64,
    y: f64,
}

/// A page the person used, now that they no longer have it.
pub(crate) struct ClosedPage {
    pub(crate) page_id: Uuid,
    pub(crate) id: Uuid,
    pub(crate) session_id: Option<Uuid>,
    pub(crate) site: Option<String>,
    pub(crate) ending: Ending,
    pub(crate) agent_pictures_withheld: bool,
    pub(crate) open_for: Duration,
    /// Held until whoever asked the person to use the page has heard what
    /// came of it, so that they do not hear that it is gone instead.
    pub(crate) _leaving: OwnedMutexGuard<()>,
}

/// What became of a page the person used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ending {
    /// They finished, and the conversation's agent has the page again.
    HandedBack,
    /// They finished with a page no agent is to have.
    Finished,
    /// They closed it without finishing.
    NotFinished,
    /// Nobody looked at it for a while, so it closed.
    LeftUnused,
    /// They finished, and it could not be made the agent's again: what they
    /// typed might still have been on it.
    NotReturned,
}

/// Why the person is done with a page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Leaving {
    Finished,
    NotFinished,
    Unused,
}

/// Held while nothing may be done on a page.
pub(super) struct Still(#[expect(dead_code, reason = "held, not read")] OwnedMutexGuard<()>);

/// Why an input was not carried out, and how much of a text went before.
struct Stopped {
    typed: usize,
    /// The field the rest of the text goes in, where that was named.
    resume: Option<String>,
    why: PersonPageError,
}

impl From<PersonPageError> for Stopped {
    fn from(why: PersonPageError) -> Self {
        Self {
            typed: 0,
            resume: None,
            why,
        }
    }
}

fn says_cursor_moved(why: &PersonPageError) -> bool {
    matches!(why, PersonPageError::Refused(why) if why == CURSOR_MOVED)
}

fn refused(message: &str) -> PersonPageError {
    PersonPageError::Refused(message.to_owned())
}

impl Now {
    /// The windows the page has opened.
    fn windows(&self) -> Vec<Page> {
        self.popups.iter().map(|popup| popup.page.clone()).collect()
    }
}

impl PersonPage {
    /// Give the person `session`'s page, taken from `slot`.
    pub(super) async fn begin(
        session_id: Option<Uuid>,
        slot: PageUse,
        session: PageSession,
        process: Arc<BrowserProcess>,
        own_port: OwnPort,
        process_secrets: Arc<Vec<String>>,
    ) -> Arc<Self> {
        session.release_unfinished_navigation().await;
        let now = Instant::now();
        let typed = Typed::continuing(session.no_pictures);
        let person = Arc::new(Self {
            id: Uuid::new_v4(),
            page_id: session.id,
            session_id,
            opened_at: chrono::Utc::now(),
            opened: now,
            process,
            own_port,
            slot,
            page: session.page.clone(),
            boxes: Arc::clone(&session.boxes),
            gate: Arc::clone(&session.sites),
            replies: session
                .told_boxes
                .values()
                .map(|told| {
                    let mut reply = told.reply.clone();
                    let secrets = super::super::combined_secrets(&session.sites, &process_secrets);
                    // Never offer a stored secret, or substitute the site's
                    // original suggestion for the answer the agent entered.
                    if swage_core::secret_masking::mask_record_text(&mut reply, &secrets) {
                        reply.clear();
                    }
                    (told.number, reply)
                })
                .collect(),
            drawing: Arc::clone(&session.drawing),
            session: Mutex::new(Some(session)),
            acting: Arc::default(),
            now: std::sync::Mutex::new(Now {
                popups: Vec::new(),
                closed: Vec::new(),
                setting_up: None,
                opening: None,
                going_to: None,
                typed,
                typing_in: None,
                pressed: None,
                key_down: None,
                title: String::new(),
                site: None,
                problem: None,
                last_input: now,
                last_view: now,
            }),
            changed: Notify::new(),
            closed: CancellationToken::new(),
        });
        person.gate().with_person = true;
        person.slot.free_with_browser(person.closed.clone());
        // A page that takes no commands is told as such by the first view.
        let (setting_up, set_up) = person.set_up(&person.page);
        person.now().setting_up = Some(setting_up);
        person.until_set_up(set_up).await;
        if let Some(open) = person.boxes.now() {
            person.now().site = open.url.as_deref().and_then(site_of);
        } else if let Ok(Some(address)) = person.page.url().await {
            person.now().site = site_of(&address);
        }
        person
    }

    pub(super) fn browser_closed(&self) -> bool {
        self.process.closed.is_cancelled()
    }

    pub(super) fn unseen_for(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.now().last_view)
    }

    pub(crate) fn summary(&self) -> BrowserPageSummary {
        BrowserPageSummary {
            id: self.id,
            session_id: self.session_id,
            site: self.now().site.clone(),
            opened_at: self.opened_at.to_rfc3339(),
        }
    }

    fn now(&self) -> MutexGuard<'_, Now> {
        self.now.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn gate(&self) -> MutexGuard<'_, SiteGate> {
        self.gate.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Set up `page`, or a window it opened, for the person. That goes on until
    /// the page has taken it: a message can put it off, and whoever is waiting
    /// for it can go away.
    fn set_up(self: &Arc<Self>, page: &Page) -> (AbortOnDropHandle<()>, oneshot::Receiver<()>) {
        let (done, set_up) = oneshot::channel();
        let person = Arc::downgrade(self);
        let page = page.clone();
        let setting_up = tokio::spawn(async move {
            while let Some(person) = person.upgrade() {
                // The page is in no window, and so in none that has the focus.
                // Without focus it draws no cursor and may ignore what is
                // typed. A page that is showing a box takes both of these once
                // that is answered, so neither waits for the other to be sent.
                let taken = person
                    .answer(async {
                        let (laid_out, focused) = tokio::join!(
                            person.lay_out(&page),
                            page.execute(SetFocusEmulationEnabledParams::new(true))
                        );
                        laid_out?;
                        focused.map(drop)
                    })
                    .await;
                if taken.is_some() || person.has_closed(page.target_id()).await {
                    break;
                }
                let boxes = Arc::clone(&person.boxes);
                drop(person);
                boxes.all_answered().await;
                tokio::time::sleep(SET_UP_AGAIN).await;
            }
            // Nobody may be waiting any more.
            let _ = done.send(());
        });
        (AbortOnDropHandle::new(setting_up), set_up)
    }

    /// Wait for a page to be set up, for as long as it may be able to be.
    async fn until_set_up(&self, set_up: oneshot::Receiver<()>) {
        self.answer(async {
            set_up
                .await
                .map_err(|error| CdpError::msg(error.to_string()))
        })
        .await;
    }

    /// The page the person sees: the newest window the page has opened, as a
    /// site's sign-in through another often does, or the page itself.
    async fn on_top(self: &Arc<Self>) -> Result<Page, CdpError> {
        let mut open = self.process.browser.read().await.pages().await?;
        let mut opened = Vec::new();
        {
            let mut now = self.now();
            now.closed
                .retain(|closed| open.iter().any(|page| page.target_id() == closed));
            open.retain(|page| !now.closed.contains(page.target_id()));
            now.popups.retain(|popup| {
                open.iter()
                    .any(|page| page.target_id() == popup.page.target_id())
            });
            for page in &open {
                let is_popup = |target: &TargetId| {
                    now.popups
                        .iter()
                        .any(|popup| popup.page.target_id() == target)
                };
                let ours = page
                    .opener_id()
                    .as_ref()
                    .is_some_and(|opener| opener == self.page.target_id() || is_popup(opener));
                let known = page.target_id() == self.page.target_id() || is_popup(page.target_id());
                if ours && !known {
                    let (setting_up, set_up) = self.set_up(page);
                    now.popups.push(Window {
                        page: page.clone(),
                        _setting_up: setting_up,
                    });
                    opened.push(set_up);
                }
            }
        }
        for set_up in opened {
            self.until_set_up(set_up).await;
        }
        Ok(self
            .now()
            .popups
            .last()
            .map_or(&self.page, |popup| &popup.page)
            .clone())
    }

    /// The page or the window that `target` names, where it is still open.
    fn window(&self, target: &str) -> Option<Page> {
        if self.page.target_id().as_ref() == target {
            return Some(self.page.clone());
        }
        self.now()
            .popups
            .iter()
            .map(|popup| &popup.page)
            .find(|page| page.target_id().as_ref() == target)
            .cloned()
    }

    /// Wait for the page to answer `command`, for as long as it may be able to.
    /// A page that is gone, or that a message holds up, leaves no answer.
    async fn answer<T>(&self, command: impl Future<Output = Result<T, CdpError>>) -> Option<T> {
        tokio::select! {
            biased;
            answered = command => match answered {
                Ok(answer) => Some(answer),
                Err(error) => {
                    debug!(%error, "a page the person is using did not take a command");
                    None
                }
            },
            _ = self.boxes.opens(None) => None,
            () = tokio::time::sleep(ANSWER_WAIT) => None,
        }
    }

    /// A window can answer an input by showing a message or closing
    /// itself before Chromium acknowledges the command.
    async fn send_input<T>(
        &self,
        page: &Page,
        command: impl Future<Output = Result<T, CdpError>>,
    ) -> Result<(), PersonPageError> {
        let popup = page.target_id() != self.page.target_id();
        tokio::select! {
            answered = self.answer(command) => {
                if answered.is_some() || self.boxes.now().is_some()
                    || (popup && self.has_closed(page.target_id()).await)
                {
                    Ok(())
                } else {
                    Err(refused(NOT_ANSWERING))
                }
            }
            () = self.closes(page), if popup => Ok(()),
        }
    }

    /// Run `use_of_page` until it ends, or the page is no longer the
    /// person's.
    async fn while_open<T>(
        &self,
        use_of_page: impl Future<Output = Result<T, PersonPageError>>,
    ) -> Result<T, PersonPageError> {
        tokio::select! {
            biased;
            () = self.closed.cancelled() => Err(PersonPageError::Closed),
            () = self.process.closed.cancelled() => Err(PersonPageError::BrowserStopped),
            result = use_of_page => result,
        }
    }

    /// What the page shows, once it is not what `seen` names, or after
    /// [`VIEW_WAIT`].
    pub(crate) async fn view(
        self: &Arc<Self>,
        seen: Option<&str>,
    ) -> Result<BrowserPageView, PersonPageError> {
        let until = Instant::now() + VIEW_WAIT;
        self.while_open(async {
            loop {
                self.now().last_view = Instant::now();
                let changed = self.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                let view = self.look().await?;
                if seen != Some(view.stamp.as_str()) || Instant::now() >= until {
                    return Ok(view);
                }
                let pause = if self.now().last_input.elapsed() < CLOSE_WATCH {
                    LOOK_AGAIN_AT_ONCE
                } else {
                    LOOK_AGAIN
                };
                tokio::select! {
                    () = tokio::time::sleep(pause) => {}
                    () = changed => {}
                    _ = self.boxes.opens(view.dialog.as_ref().map(|open| open.id)) => {}
                }
            }
        })
        .await
    }

    async fn look(self: &Arc<Self>) -> Result<BrowserPageView, PersonPageError> {
        let (page, address) = loop {
            let page = self.on_top().await.map_err(not_answering)?;
            match tokio::time::timeout(ADDRESS_WAIT, page.url()).await {
                Ok(Ok(address)) => break (page, Some(address.unwrap_or_default())),
                // The DevTools client answers this for any page it is done
                // setting up. A window whose website has yet to answer is
                // not, nor is one that asked something before it could be
                // heard: neither can be read, and both can be closed.
                Err(_) => break (page, None),
                // A window that has closed since it was listed.
                Ok(Err(_))
                    if page.target_id() != self.page.target_id()
                        && self.has_closed(page.target_id()).await => {}
                Ok(Err(error)) => return Err(not_answering(error)),
            }
        };
        // Chromium keeps the page it shows for an address that did not open
        // until the next one arrives, and answers nothing about it meanwhile.
        // It tells of a failure the person has already put right.
        let going_to = self.now().going_to.clone();
        if let Some(url) = going_to
            && address
                .as_ref()
                .is_some_and(|address| address.starts_with(ERROR_PAGE))
            && self.boxes.now().is_none()
        {
            return Ok(self.on_the_way_to(&page, &url));
        }
        // A message anywhere on the page holds up all of it.
        let (picture, read) = match self.boxes.now() {
            Some(_) => (None, None),
            None if address.is_none() => (None, None),
            None => tokio::join!(
                self.answer(self.draw(&page)),
                // Reserve time to return the main controls before answer expires.
                self.answer(reading::read(&page, ANSWER_WAIT * 4 / 5))
            ),
        };
        // A page that was still loading may have got to its own address before
        // the message that ended the wait.
        let address = match address {
            Some(before) if self.boxes.now().is_some() => {
                match tokio::time::timeout(ADDRESS_WAIT, page.url()).await {
                    Ok(Ok(Some(now))) => Some(now),
                    _ => Some(before),
                }
            }
            address => address,
        };
        // Chromium puts a page of its own where one did not open, which still
        // names the address that was asked for.
        let failed = match &address {
            Some(address) if address.starts_with(ERROR_PAGE) => {
                Some(self.answer(failed_address(&page)).await.flatten())
            }
            _ => None,
        };
        let open = self.boxes.now();
        let asked_from = open.as_ref().map(|open| open.url.clone());
        let address = match failed.clone() {
            Some(failed) => Some(failed.unwrap_or_default()),
            None => address.or_else(|| {
                // A window that asks as it loads can tell of itself only
                // through that.
                open.as_ref()?.page_address(page.target_id())
            }),
        };
        let dialog = open.map(|open| {
            let mut shown = open.shown.clone();
            if let Some(reply) = self.replies.get(&shown.id)
                && shown.kind == swage_protocol::client::browser_page::BrowserPageDialogKind::Prompt
            {
                shown.suggestion = Some(reply.clone());
            }
            shown
        });
        let (title, problem) = {
            let mut now = self.now();
            if let Some(address) = asked_from
                .as_ref()
                .or(address.is_some().then_some(&address))
            {
                // One that did not open is no page of that website's.
                now.site = address
                    .as_deref()
                    .filter(|_| failed.is_none())
                    .and_then(site_of);
            }
            if let Some(read) = &read {
                now.title.clone_from(&read.title);
            }
            if dialog.is_some() {
                (String::new(), None)
            } else {
                let problem = now.problem.clone().or_else(|| {
                    // Gone back to, or reached by a link, it was not asked for
                    // here.
                    let url = Url::parse(failed.as_ref()?.as_deref()?).ok()?;
                    Some(did_not_open(&url, None))
                });
                (now.title.clone(), problem)
            }
        };
        let Reading {
            parts,
            parts_missing,
            ..
        } = read.unwrap_or_default();
        let mut view = BrowserPageView {
            stamp: String::new(),
            address: address.unwrap_or_default(),
            title,
            window: page.target_id().as_ref().to_owned(),
            agent_pictures_withheld: self.session_id.is_some()
                && self.now().typed.pictures_withheld(),
            popup: page.target_id() != self.page.target_id(),
            picture,
            parts,
            parts_missing,
            dialog,
            problem,
        };
        view.stamp = stamp(&view);
        Ok(view)
    }

    /// What there is to see while the page leaves one that did not open for
    /// `url`.
    fn on_the_way_to(&self, page: &Page, url: &Url) -> BrowserPageView {
        let host = url.host_str().unwrap_or("the page");
        let mut view = BrowserPageView {
            stamp: String::new(),
            address: url.to_string(),
            title: format!("Opening {host}…"),
            window: page.target_id().as_ref().to_owned(),
            agent_pictures_withheld: self.session_id.is_some()
                && self.now().typed.pictures_withheld(),
            popup: page.target_id() != self.page.target_id(),
            picture: None,
            parts: Vec::new(),
            parts_missing: false,
            dialog: None,
            problem: None,
        };
        view.stamp = stamp(&view);
        view
    }

    /// A picture of `page`, asked for again where the browser is slow with it
    /// ([`DRAW_WAITS`]).
    ///
    /// For as long as it draws, the browser has the page at another scale, and
    /// it then puts back what it found as it began. A request that finds the
    /// page as an unanswered one left it would put that back for good, and
    /// every touch would miss from then on. One answered late puts back a size
    /// the person may have changed since. The page is given its own size
    /// after both.
    async fn draw(self: &Arc<Self>, page: &Page) -> Result<BrowserPagePicture, CdpError> {
        let drawing = Arc::clone(&self.drawing).lock_owned().await;
        if self.closed.is_cancelled() {
            return Err(CdpError::msg("the person has left the page"));
        }
        let Size { width, height, .. } = *drawing;
        let person = Arc::clone(self);
        let page = page.clone();
        // The browser goes on drawing though nobody waits for the picture, so
        // the turn lasts until it has answered.
        let jpeg = tokio::spawn(async move {
            for wait in DRAW_WAITS {
                let mut asked = tokio::spawn({
                    let page = page.clone();
                    async move {
                        page.screenshot(
                            CaptureScreenshotParams::builder()
                                .format(CaptureScreenshotFormat::Jpeg)
                                .quality(70)
                                .optimize_for_speed(true)
                                .build(),
                        )
                        .await
                    }
                });
                if let Ok(picture) = tokio::time::timeout(wait, &mut asked).await {
                    // The page is told that its scale is back as the picture
                    // comes, and may take a touch before it hears, which then
                    // lands nearer its corner than the person put it. It
                    // answers this only once it has heard.
                    tokio::spawn(async move {
                        let heard = page.execute(GetLayoutMetricsParams::default());
                        let _ = tokio::time::timeout(SCALE_WAIT, heard).await;
                        drop(drawing);
                    });
                    return picture.map_err(|error| CdpError::msg(error.to_string()))?;
                }
                // The browser takes this as it comes, though a busy page
                // answers later.
                let _ = tokio::time::timeout(SIZE_WAIT, Self::set_size(&page, *drawing)).await;
                let (person, page) = (Arc::clone(&person), page.clone());
                tokio::spawn(async move {
                    if matches!(asked.await, Ok(Ok(_))) {
                        person.answer(person.lay_out(&page)).await;
                    }
                });
            }
            Err(CdpError::Timeout)
        })
        .await
        .map_err(|error| CdpError::msg(error.to_string()))??;
        Ok(BrowserPagePicture {
            jpeg_base64: BASE64.encode(jpeg),
            width,
            height,
        })
    }

    /// Give `page` the room the person has for it.
    async fn lay_out(&self, page: &Page) -> Result<(), CdpError> {
        let size = self.drawing.lock().await;
        Self::set_size(page, *size).await
    }

    /// Do that in the turn at drawing the caller already has.
    async fn set_size(page: &Page, size: Size) -> Result<(), CdpError> {
        page.execute(SetDeviceMetricsOverrideParams::new(
            size.width,
            size.height,
            size.scale,
            false,
        ))
        .await
        .map(drop)
    }

    /// Carry out `inputs` in order, as far as the first that cannot be done,
    /// on the window `on` names: the one that the person saw as they did them.
    pub(crate) async fn act(
        self: &Arc<Self>,
        inputs: Vec<BrowserPageInput>,
        on: Option<String>,
    ) -> Result<BrowserPageInputResponse, PersonPageError> {
        let _acting = self.acting.lock().await;
        self.while_open(async {
            let on_top = self.on_top().await.map_err(not_answering)?;
            let on = on.unwrap_or_else(|| on_top.target_id().as_ref().to_owned());
            let mut done = 0;
            for input in inputs {
                let carried_out = self.act_on_one(input, &on).await;
                self.now().last_input = Instant::now();
                self.changed.notify_waiters();
                match carried_out {
                    Ok(()) => done += 1,
                    Err(Stopped {
                        typed,
                        resume,
                        why: PersonPageError::Refused(why),
                    }) => {
                        return Ok(BrowserPageInputResponse {
                            done,
                            typed: typed.try_into().unwrap_or(u32::MAX),
                            resume,
                            stopped: Some(why),
                        });
                    }
                    Err(stopped) => return Err(stopped.why),
                }
            }
            Ok(BrowserPageInputResponse {
                done,
                typed: 0,
                resume: None,
                stopped: None,
            })
        })
        .await
    }

    async fn act_on_one(
        self: &Arc<Self>,
        input: BrowserPageInput,
        on: &str,
    ) -> Result<(), Stopped> {
        // A window opened since is set up before anything is done in it.
        self.on_top().await.map_err(not_answering)?;
        let page = match (self.window(on), &input) {
            (Some(page), _) => page,
            // These are for the page as a whole.
            (
                None,
                BrowserPageInput::Open { .. }
                | BrowserPageInput::Resize { .. }
                | BrowserPageInput::AnswerDialog { .. },
            ) => self.page.clone(),
            // The window was to close, or did as the button went down.
            (
                None,
                BrowserPageInput::ClosePopup
                | BrowserPageInput::Scroll { .. }
                | BrowserPageInput::Pointer {
                    phase: BrowserPointerPhase::Move | BrowserPointerPhase::Up,
                    ..
                },
            ) => {
                // The button may be down on the page beneath.
                if matches!(
                    input,
                    BrowserPageInput::Pointer {
                        phase: BrowserPointerPhase::Up,
                        ..
                    }
                ) {
                    self.let_go().await?;
                }
                return Ok(());
            }
            (None, _) => return Err(refused(WINDOW_GONE).into()),
        };
        self.let_key_up().await;
        if self.boxes.now().is_some() {
            match input {
                BrowserPageInput::AnswerDialog { .. }
                | BrowserPageInput::ClosePopup
                | BrowserPageInput::Resize { .. } => {}
                // The button went down before the message came, and is let go
                // on the page once that is answered.
                BrowserPageInput::Pointer {
                    phase: BrowserPointerPhase::Move | BrowserPointerPhase::Up,
                    ..
                } => return Ok(()),
                _ => {
                    return Err(refused(ANSWER_FIRST).into());
                }
            }
        }
        // What is typed next may go somewhere else.
        if matches!(
            input,
            BrowserPageInput::Pointer {
                phase: BrowserPointerPhase::Down,
                ..
            } | BrowserPageInput::Press { .. }
                | BrowserPageInput::Fill { .. }
                | BrowserPageInput::Choose { .. }
                | BrowserPageInput::Open { .. }
                | BrowserPageInput::Back
                | BrowserPageInput::Reload
                | BrowserPageInput::ClosePopup
                | BrowserPageInput::AnswerDialog { .. }
        ) {
            self.leave_off_typing(&page).await;
        }
        // The person goes on typing after a message where they were, and a key
        // is for the field they typed in.
        if !matches!(
            input,
            BrowserPageInput::Text { into: None, .. }
                | BrowserPageInput::Key { .. }
                | BrowserPageInput::AnswerDialog { .. }
                | BrowserPageInput::Scroll { .. }
                | BrowserPageInput::Resize { .. }
                | BrowserPageInput::Pointer {
                    phase: BrowserPointerPhase::Move | BrowserPointerPhase::Up,
                    ..
                }
        ) {
            self.now().typing_in = None;
        }
        match input {
            BrowserPageInput::Pointer { phase, x, y } => self.point(&page, phase, x, y).await?,
            BrowserPageInput::Scroll { x, y, across, down } => {
                let mut wheel =
                    DispatchMouseEventParams::new(DispatchMouseEventType::MouseWheel, x, y);
                wheel.delta_x = Some(across);
                wheel.delta_y = Some(down);
                self.point_at(&page, wheel).await?;
            }
            BrowserPageInput::Key {
                key,
                shift,
                control,
                alt,
                meta,
            } => {
                self.key(&page, &key, Modifiers::new(shift, control, alt, meta))
                    .await?;
            }
            BrowserPageInput::Text { text, into } => {
                if let Some(field) = &into {
                    self.give_cursor(&page, field).await?;
                }
                let text = Text {
                    text: &text,
                    into: into.as_deref(),
                    replacing: false,
                };
                self.type_text(&page, text).await?;
            }
            BrowserPageInput::Press { reference } => {
                self.use_part(&page, &reference, Act::Press).await?;
            }
            BrowserPageInput::Fill { reference, text } => {
                self.use_part(&page, &reference, Act::Fill(&text)).await?;
                self.leave_off_typing(&page).await;
                // A key that follows is for the field, however it was filled.
                self.now().typing_in.get_or_insert_with(|| TypingIn {
                    window: page.target_id().clone(),
                    field: FieldPart {
                        reference,
                        room: None,
                    },
                    then: Vec::new(),
                    rubbed_out: false,
                });
            }
            BrowserPageInput::Choose {
                reference,
                position,
            } => {
                self.use_part(&page, &reference, Act::Choose(position))
                    .await?;
            }
            BrowserPageInput::Open { address } => {
                let url = self.address(&address).await?;
                self.open(url).await;
            }
            BrowserPageInput::Back => self.go_back(&page).await?,
            BrowserPageInput::Reload => {
                self.send_input(&page, page.execute(ReloadParams::default()))
                    .await?;
            }
            BrowserPageInput::ClosePopup => {
                if page.target_id() != self.page.target_id()
                    && !self.close_target(page.target_id()).await
                {
                    return Err(refused(WINDOW_STAYS).into());
                }
            }
            BrowserPageInput::AnswerDialog { id, accept, text } => {
                self.answer_dialog(id, accept, text).await?;
                self.let_go().await?;
            }
            BrowserPageInput::Resize {
                width,
                height,
                scale,
            } => {
                let size = Size::within_reason(width, height, scale);
                let popups = self.now().windows();
                *self.drawing.lock().await = size;
                for page in std::iter::once(&self.page).chain(&popups) {
                    self.answer(self.lay_out(page)).await;
                }
            }
        }
        Ok(())
    }

    async fn point(
        &self,
        page: &Page,
        phase: BrowserPointerPhase,
        x: f64,
        y: f64,
    ) -> Result<(), PersonPageError> {
        use DispatchMouseEventType::{MouseMoved, MousePressed};
        match phase {
            BrowserPointerPhase::Down => {
                // It cannot go down twice: the client's word that it was let
                // go never came.
                self.let_go().await?;
                // A page expects a pointer to arrive before it presses.
                self.point_at(page, pointer(MouseMoved, x, y, false))
                    .await?;
                if self.boxes.now().is_some() {
                    return Err(refused(MESSAGE_BEFORE));
                }
                self.now().pressed = Some(Pressed {
                    page: page.clone(),
                    x,
                    y,
                });
                if !self
                    .point_at(page, pointer(MousePressed, x, y, true))
                    .await?
                {
                    self.now().pressed = None;
                    return Err(refused(MESSAGE_BEFORE));
                }
            }
            BrowserPointerPhase::Move => {
                let held = {
                    let mut now = self.now();
                    now.pressed.as_mut().map(|pressed| {
                        (pressed.x, pressed.y) = (x, y);
                        pressed.page.clone()
                    })
                };
                self.point_at(
                    held.as_ref().unwrap_or(page),
                    pointer(MouseMoved, x, y, held.is_some()),
                )
                .await?;
            }
            BrowserPointerPhase::Up => {
                // Pressing may have opened a window over the page it was on.
                let held = self.now().pressed.take().map_or_else(
                    || Pressed {
                        page: page.clone(),
                        x,
                        y,
                    },
                    |held| Pressed { x, y, ..held },
                );
                self.release(held).await?;
            }
        }
        Ok(())
    }

    /// Let go of the pointer's button, where it is still down.
    async fn let_go(&self) -> Result<(), PersonPageError> {
        // Under another message it stays down until that is answered.
        if self.boxes.now().is_some() {
            return Ok(());
        }
        let held = self.now().pressed.take();
        if let Some(held) = held {
            self.release(held).await?;
        }
        Ok(())
    }

    /// Let the button come up. A message that opens before the page has been
    /// told leaves it down until that is answered.
    async fn release(&self, held: Pressed) -> Result<(), PersonPageError> {
        let release = pointer(DispatchMouseEventType::MouseReleased, held.x, held.y, false);
        let sent = self.point_at(&held.page, release).await;
        if !matches!(sent, Ok(true)) {
            self.now().pressed = Some(held);
        }
        sent.map(drop)
    }

    /// Send the pointer to the page. Gives whether it went: a message may open
    /// before its turn comes.
    async fn point_at(
        &self,
        page: &Page,
        event: DispatchMouseEventParams,
    ) -> Result<bool, PersonPageError> {
        let sent = AtomicBool::new(false);
        self.send_input(page, async {
            let _still = self.drawing.lock().await;
            sent.store(true, Ordering::Relaxed);
            page.execute(event).await
        })
        .await?;
        Ok(sent.into_inner())
    }

    /// Press `key` and let it go, whatever the page does in between: a message
    /// holds up its coming up until that is answered.
    async fn press(
        &self,
        page: &Page,
        key: &'static KeyDefinition,
        modifiers: Modifiers,
    ) -> Result<(), PersonPageError> {
        let mut pressing = tokio::spawn({
            let page = page.clone();
            async move { typing::press(&page, key, modifiers).await }
        });
        let sent = self
            .send_input(page, async {
                (&mut pressing)
                    .await
                    .map_err(|error| CdpError::msg(error.to_string()))?
            })
            .await;
        self.keep_down(page, pressing);
        sent
    }

    /// Remember a key that has not come up yet.
    fn keep_down(&self, page: &Page, pressing: tokio::task::JoinHandle<Result<(), CdpError>>) {
        if !pressing.is_finished() {
            self.now().key_down = Some(KeyDown {
                page: page.clone(),
                pressing,
            });
        }
    }

    /// Wait for the last key to come up, so that nothing is done with it down.
    async fn let_key_up(&self) {
        if self.boxes.now().is_some() {
            return;
        }
        let held = self.now().key_down.take();
        if let Some(KeyDown { page, mut pressing }) = held {
            tokio::select! {
                _ = &mut pressing => {}
                _ = self.boxes.opens(None) => self.keep_down(&page, pressing),
                () = self.closes(&page) => {}
                () = tokio::time::sleep(ANSWER_WAIT) => {}
            }
        }
    }

    async fn key(&self, page: &Page, name: &str, modifiers: Modifiers) -> Result<(), Stopped> {
        if name.chars().count() == 1 && !modifiers.command() {
            let text = Text {
                text: name,
                into: None,
                replacing: false,
            };
            return self.type_text(page, text).await;
        }
        let key =
            typing::key(name).ok_or_else(|| refused("That key can't be sent to the page."))?;
        let mut place = match self.where_typing_went(page).await {
            Err(why) if says_cursor_moved(&why) => return Err(refused(KEY_NOT_PRESSED).into()),
            Err(_) if self.boxes.now().is_some() => return Err(refused(MESSAGE_BEFORE).into()),
            place => place?,
        };
        let edits = matches!(name, "Backspace" | "Delete");
        if edits && place.is_none() {
            place = TypingIn::new(page, &self.cursor_field(page).await?, None);
        }
        let rubs_out = name == "Backspace" && !modifiers.command();
        if rubs_out {
            self.now().typed.rub_out();
        } else {
            self.leave_off_typing(page).await;
        }
        // Any other key may be there to move the cursor.
        self.now().typing_in = place.filter(|_| edits).map(|place| TypingIn {
            rubbed_out: true,
            ..place
        });
        self.press(page, key, modifiers).await?;
        if name == "Delete" || modifiers.command() {
            self.now().typed.may_have_changed();
        }
        Ok(())
    }

    /// Give the field `reference` names the page's cursor, where it has not
    /// got it.
    async fn give_cursor(&self, page: &Page, reference: &str) -> Result<(), PersonPageError> {
        match self.ask_part(page, reference, Act::Ask).await? {
            Next::Type => return Ok(()),
            Next::Elsewhere => self.leave_off_typing(page).await,
            Next::Message => return Err(refused(ANSWER_FIRST)),
            _ => return Err(refused(FIELD_GONE)),
        }
        match self.ask_part(page, reference, Act::Enter).await? {
            Next::Type => Ok(()),
            Next::Message => Err(refused(ANSWER_FIRST)),
            _ => Err(refused(FIELD_GONE)),
        }
    }

    /// Type `text`, as far as the page takes it.
    async fn type_text(&self, page: &Page, text: Text<'_>) -> Result<(), Stopped> {
        // Text that follows on from the last goes on where that went.
        if text.into.is_none() {
            self.where_typing_went(page).await?;
        }
        let before = self.cursor_field(page).await?;
        let mut place = TypingIn::new(page, &before, text.into);
        let ended = self.type_on(page, text, &before, &mut place).await;
        // The page may have made it another kind of field part-way.
        if before.kind == FieldKind::Open
            && let Ok(after) = self.cursor_field(page).await
            && after.kind == FieldKind::Kept
        {
            let typed = ended
                .as_ref()
                .err()
                .map_or(usize::MAX, |stopped| stopped.typed);
            let typed: String = text.text.chars().take(typed).collect();
            self.now().typed.add(&typed, &after);
        }
        // Told that the cursor has moved, the person goes on where it is.
        let moved = ended
            .as_ref()
            .is_err_and(|stopped| says_cursor_moved(&stopped.why));
        self.now().typing_in = place.filter(|_| !moved);
        ended
    }

    /// Where the person was typing, once it is known that the cursor is still
    /// there. None where they were typing nowhere, or in another window: they
    /// have seen that they are in this one.
    async fn where_typing_went(&self, page: &Page) -> Result<Option<TypingIn>, PersonPageError> {
        let went = self.now().typing_in.take();
        let Some(mut place) = went.filter(|place| place.window == *page.target_id()) else {
            return Ok(None);
        };
        match self.still_in(page, &mut place, false).await {
            Ok(()) => Ok(Some(place)),
            Err(why) => {
                // Told that the cursor has moved, the person goes on where it
                // is.
                if !says_cursor_moved(&why) {
                    self.now().typing_in = Some(place);
                }
                Err(why)
            }
        }
    }

    /// Whether the cursor is where the text is going: in the field `place`
    /// names, or in the next field of the same code once that one is full.
    async fn still_in(
        &self,
        page: &Page,
        place: &mut TypingIn,
        replacing: bool,
    ) -> Result<(), PersonPageError> {
        if place.rubbed_out {
            let cursor = self.cursor_field(page).await?;
            if let Some(now) =
                TypingIn::new(page, &cursor, None).filter(|now| now.goes_on_in(&place.field))
            {
                *place = now;
                return Ok(());
            }
        }
        let mut found = self
            .ask_part(page, &place.field.reference, Act::Ask)
            .await?;
        if found == Next::Elsewhere
            && let Some(next) = place.next()
        {
            // What it held was typed before, and is typed again.
            let ask = if replacing {
                Act::AskToReplace
            } else {
                Act::Ask
            };
            found = self.ask_part(page, &next.reference, ask).await?;
            if found == Next::Type {
                place.go_on();
            }
        }
        match found {
            Next::Type => Ok(()),
            Next::Message => Err(refused(MESSAGE_FIRST)),
            _ if self.has_closed(page.target_id()).await => Err(refused(WINDOW_CLOSED)),
            _ => Err(refused(CURSOR_MOVED)),
        }
    }

    /// Type `text` in `field`, which has the cursor, as far as the page takes
    /// it, following `place` along.
    async fn type_on(
        &self,
        page: &Page,
        Text {
            text,
            into,
            replacing,
        }: Text<'_>,
        field: &CursorField,
        place: &mut Option<TypingIn>,
    ) -> Result<(), Stopped> {
        let strokes = Stroke::all_of(text);
        let last = strokes.len().saturating_sub(1);
        // What the boxes of a code will hold is worked out from all of it.
        self.now().typed.add(text, field);
        let mut typed = 0;
        let stopped = |typed: usize, sent: usize, place: &Option<TypingIn>, why| {
            // What was sent may have arrived, and is as secret as the rest.
            for _ in sent..text.chars().count() {
                self.now().typed.rub_out();
            }
            let goes_on = |place: &TypingIn| place.next().unwrap_or(&place.field).reference.clone();
            Stopped {
                typed,
                resume: into.and(place.as_ref()).filter(|_| typed > 0).map(goes_on),
                why,
            }
        };
        for (at, stroke) in strokes.into_iter().enumerate() {
            if at > 0 && place.is_none() {
                // The page may take the first key as a call for a field.
                let cursor = self.cursor_field(page).await;
                match cursor {
                    Ok(cursor) => *place = TypingIn::new(page, &cursor, None),
                    Err(why) => return Err(stopped(typed, typed, place, why)),
                }
            }
            if let Some(place) = place
                && let Err(why) = self.still_in(page, place, replacing).await
            {
                return Err(stopped(typed, typed, &Some(place.clone()), why));
            }
            let length = stroke.text().chars().count();
            // Pressed and let go whatever comes between: a key left down by a
            // message is one the page takes for held.
            let mut sending = tokio::spawn({
                let page = page.clone();
                async move { stroke.send(&page).await }
            });
            let ended = tokio::select! {
                biased;
                sent = &mut sending => match sent {
                    Ok(Ok(())) => None,
                    error => {
                        debug!(?error, "a page did not take what was typed");
                        Some(if self.has_closed(page.target_id()).await { WINDOW_CLOSED } else { NOT_TAKEN })
                    }
                },
                // The page took it, and answered with a message.
                _ = self.boxes.opens(None) => {
                    self.keep_down(page, sending);
                    Some(MESSAGE_FIRST)
                }
                // A window it closed may never answer.
                () = self.closes(page) => Some(WINDOW_CLOSED),
                () = tokio::time::sleep(ANSWER_WAIT) => {
                    self.keep_down(page, sending);
                    Some(NOT_TAKEN_IN_TIME)
                }
            };
            let sent = typed + length;
            // Whether it arrived is not known of one the page was slow to take.
            let taken = !matches!(ended, Some(NOT_TAKEN | NOT_TAKEN_IN_TIME));
            if taken {
                typed = sent;
                if let Some(place) = place {
                    place.took(length);
                }
            }
            // The last may close a window or bring up a message, and is typed.
            let Some(why) = ended.filter(|_| at < last || !taken) else {
                continue;
            };
            let sent = if why == NOT_TAKEN { typed } else { sent };
            return Err(stopped(typed, sent, place, refused(why)));
        }
        Ok(())
    }

    /// Resolves once `page` is no longer among those the browser has open.
    async fn closes(&self, page: &Page) {
        loop {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if self.has_closed(page.target_id()).await {
                return;
            }
        }
    }

    /// Whether `page` is no longer among those the browser has open.
    async fn has_closed(&self, page: &TargetId) -> bool {
        self.process
            .browser
            .read()
            .await
            .pages()
            .await
            .is_ok_and(|open| open.iter().all(|one| one.target_id() != page))
    }

    /// The field that has the cursor of `page`, or why the page cannot tell.
    async fn cursor_field(&self, page: &Page) -> Result<CursorField, PersonPageError> {
        tokio::select! {
            biased;
            field = reading::cursor_field(page) => Ok(field.unwrap_or_else(|error| {
                debug!(%error, "the field with the cursor could not be told");
                CursorField::UNTOLD
            })),
            _ = self.boxes.opens(None) => Err(refused(ANSWER_FIRST)),
            () = tokio::time::sleep(ANSWER_WAIT) => Err(refused(NOT_ANSWERING)),
        }
    }

    /// The person is about to do something other than type on. What the keys
    /// they pressed came to is read from the field while it is still there: a
    /// password they went back into to put right is none of the runs they
    /// typed.
    async fn leave_off_typing(&self, page: &Page) {
        // A page showing a message tells nothing until that is answered.
        let read = self.boxes.now().is_none() && self.now().typed.take_changed();
        let field = if read {
            Some(self.cursor_field(page).await.unwrap_or(CursorField::UNTOLD))
        } else {
            None
        };
        let mut now = self.now();
        if let Some(field) = field {
            now.typed.held(&field);
        }
        now.typed.end_run();
    }

    /// Ask the control `reference` names for `act`.
    async fn ask_part(
        &self,
        page: &Page,
        reference: &str,
        act: Act<'_>,
    ) -> Result<Next, PersonPageError> {
        tokio::select! {
            biased;
            next = reading::act(page, reference, act) => Ok(next.unwrap_or_else(|error| {
                debug!(%error, "a control on a page the person is using could not be reached");
                Next::Gone
            })),
            _ = self.boxes.opens(None) => Ok(Next::Message),
            () = tokio::time::sleep(ANSWER_WAIT) => Err(refused(NOT_ANSWERING)),
        }
    }

    async fn use_part(&self, page: &Page, reference: &str, act: Act<'_>) -> Result<(), Stopped> {
        // The page may show a message as the control takes the cursor, with
        // nothing done to it yet.
        let whole = match self.ask_part(page, reference, Act::Ready).await? {
            Next::Use { whole } => whole,
            Next::Message => return Err(refused(MESSAGE_BEFORE).into()),
            _ => return Err(refused(PART_CHANGED).into()),
        };
        let text = match act {
            Act::Fill(text) if !whole => Some(text),
            _ => None,
        };
        let key = match (self.ask_part(page, reference, act).await?, text) {
            // The control took it, and the page answered with a message.
            (Next::Done, _) | (Next::Message, None) => return Ok(()),
            (Next::Message, Some(_)) => return Err(refused(MESSAGE_BEFORE).into()),
            (Next::Type, Some(text)) if !text.is_empty() => {
                // Sent again, it takes the place of all that got there.
                let text = Text {
                    text,
                    into: Some(reference),
                    replacing: true,
                };
                return self
                    .type_text(page, text)
                    .await
                    .map_err(|stopped| stopped.why.into());
            }
            // Nothing replaces what is selected.
            (Next::Type, _) => "Delete",
            (Next::Key(key), _) => key,
            _ => return Err(refused(PART_CHANGED).into()),
        };
        let key = typing::key(key).expect("the keyboard has its named keys");
        self.press(page, key, Modifiers::default()).await?;
        Ok(())
    }

    /// The address the person asked for, with the scheme they left out.
    async fn address(&self, typed: &str) -> Result<Url, PersonPageError> {
        let url = web_address(typed)?;
        if self.own_port.refusal(&url).await.is_some() {
            return Err(PersonPageError::own_address());
        }
        Ok(url)
    }

    /// Set the page off to `url`, in place of any address still opening. The
    /// person watches it load, so nothing waits for it.
    pub(super) async fn open(self: &Arc<Self>, url: Url) {
        {
            let mut now = self.now();
            now.problem = None;
            now.opening = None;
            now.going_to = Some(url.clone());
        }
        self.close_windows().await;
        if let Some(session) = self.session.lock().await.as_ref() {
            session.release_unfinished_navigation().await;
        }
        self.gate().unfinished_navigation = true;
        let owner = Arc::downgrade(self);
        let page = self.page.clone();
        let opening = tokio::spawn(async move {
            // The failure can be reported before the error page arrives.
            // Keep it through failed reloads, until a real page opens.
            let navigations = page.event_listener::<EventFrameNavigated>().await;
            let went = page.goto(NavigateParams::new(url.as_str())).await;
            {
                let Some(person) = owner.upgrade() else {
                    return;
                };
                person.gate().unfinished_navigation = false;
                match went {
                    Ok(_) => {
                        person.now().going_to = None;
                        return;
                    }
                    Err(CdpError::ChromeMessage(reason)) => {
                        let mut now = person.now();
                        now.going_to = None;
                        now.problem = Some(did_not_open(&url, Some(&reason)));
                    }
                    // It may yet arrive.
                    Err(error) => debug!(%error, "an address is slow to open"),
                }
                person.changed.notify_waiters();
            }
            let Ok(mut navigations) = navigations else {
                return;
            };
            while let Some(event) = navigations.next().await {
                let frame = &event.frame;
                if frame.parent_id.is_some() {
                    continue;
                }
                let Some(person) = owner.upgrade() else {
                    return;
                };
                person.now().going_to = None;
                if frame.unreachable_url.is_none() && !frame.url.starts_with(ERROR_PAGE) {
                    person.now().problem = None;
                    person.changed.notify_waiters();
                    return;
                }
            }
        });
        self.now().opening = Some(AbortOnDropHandle::new(opening));
    }

    async fn go_back(&self, page: &Page) -> Result<(), PersonPageError> {
        let history = self
            .answer(page.execute(GetNavigationHistoryParams::default()))
            .await
            .ok_or_else(|| refused(NOT_ANSWERING))?;
        let before = usize::try_from(history.result.current_index)
            .ok()
            .and_then(|current| current.checked_sub(1))
            .and_then(|before| history.result.entries.get(before))
            // Every page starts empty, which is nowhere to go back to.
            .filter(|entry| entry.url != "about:blank");
        if let Some(before) = before {
            self.send_input(
                page,
                page.execute(NavigateToHistoryEntryParams::new(before.id)),
            )
            .await?;
            self.now().problem = None;
        }
        Ok(())
    }

    /// Answer the message numbered `id`.
    async fn answer_dialog(
        &self,
        id: u32,
        accept: bool,
        text: Option<String>,
    ) -> Result<(), PersonPageError> {
        // Only a text that is given with a yes reaches the page.
        let given = text.clone().filter(|_| accept);
        let answer = self.boxes.answer(id, accept, text);
        let answered = tokio::time::timeout(ANSWER_WAIT, answer).await;
        if let Some(text) = given
            && !matches!(answered, Ok(Ok(false)))
        {
            let mut now = self.now();
            // A message does not say what it wants the text for.
            now.typed.add(&text, &CursorField::UNTOLD);
            now.typed.end_run();
        }
        match answered {
            Ok(Ok(true)) => Ok(()),
            Ok(Ok(false)) => Err(refused(MESSAGE_CLOSED)),
            Ok(Err(error)) => {
                debug!(%error, "a page's message box could not be answered");
                Err(refused(NO_ANSWER_TAKEN))
            }
            Err(_) => Err(refused(NO_ANSWER_TAKEN)),
        }
    }

    /// A page can be discarded or replaced before the person has seen it.
    /// Include windows inherited from the agent and those still starting up,
    /// as well as any the view found through their opener.
    async fn close_windows(&self) {
        let mut targets = self.process.listened_pages.targets(&self.boxes);
        {
            let now = self.now();
            for popup in &now.popups {
                let id = popup.page.target_id();
                if !targets.contains(id) {
                    targets.push(id.clone());
                }
            }
            targets.retain(|id| id != self.page.target_id() && !now.closed.contains(id));
        }
        for target in targets {
            self.close_target(&target).await;
        }
    }

    /// Close `page` whatever it would say to being left. Gives whether it
    /// closed: one that has not is still the person's to see and to close.
    async fn close_target(&self, target: &TargetId) -> bool {
        // Goes on though it takes longer than anyone waits.
        let closing = tokio::spawn({
            let (process, target) = (Arc::clone(&self.process), target.clone());
            async move { process.close_page(target).await }
        });
        match tokio::time::timeout(ANSWER_WAIT, closing).await {
            // Chromium answers a moment before the page is gone.
            Ok(Ok(Ok(()))) => {}
            failed => {
                debug!(?failed, "a page the person used did not close");
                if !self.has_closed(target).await {
                    return false;
                }
            }
        }
        let mut now = self.now();
        now.closed.push(target.clone());
        now.popups.retain(|popup| popup.page.target_id() != target);
        true
    }

    /// Whether the page can go back to its agent as it stands: what it is
    /// showing over itself would be lost, or be the agent's to deal with.
    /// Nothing more is done on it for as long as the answer is held.
    pub(super) async fn may_be_handed_back(self: &Arc<Self>) -> Result<Still, PersonPageError> {
        // The last input can itself open a window or leave a message.
        let still = Still(Arc::clone(&self.acting).lock_owned().await);
        let top = self
            .while_open(async { self.on_top().await.map_err(not_answering) })
            .await?;
        if self.boxes.now().is_some() {
            return Err(refused(ANSWER_BEFORE_HANDING_BACK));
        }
        if top.target_id() != self.page.target_id() {
            return Err(refused(WINDOW_BEFORE_HANDING_BACK));
        }
        Ok(still)
    }

    /// End the person's use of the page. One they finished with goes back to
    /// the conversation it came from, without the passwords and codes they
    /// typed; any other closes.
    /// `still` is held from when the page was found fit to go back, where it
    /// was asked. `give` is told the host a page goes back on, before any call
    /// of the agent's can reach it.
    pub(super) async fn close(
        self: &Arc<Self>,
        leaving: Leaving,
        still: Option<Still>,
        idle: Duration,
        give: impl FnOnce(Uuid, String),
    ) -> ClosedPage {
        let told_first = self.slot.leave().await;
        if leaving != Leaving::Finished {
            self.closed.cancel();
        }
        let _still = match still {
            Some(still) => still,
            None => Still(Arc::clone(&self.acting).lock_owned().await),
        };
        self.closed.cancel();
        // A box holds up what is asked of the page as it closes.
        // A page may put up another as soon as one is answered, and go on.
        for _ in 0..MOST_ANSWERED {
            let Some(open) = self.boxes.now() else {
                break;
            };
            if let Err(error) = self.answer_dialog(open.number, false, None).await {
                debug!(%error, "a message stayed on a page that is closing");
                break;
            }
        }
        let finished = leaving == Leaving::Finished;
        if finished && let Ok(page) = self.on_top().await {
            self.leave_off_typing(&page).await;
        }
        {
            let mut now = self.now();
            now.opening = None;
            now.going_to = None;
            now.setting_up = None;
        }
        self.close_windows().await;
        let session = self.session.lock().await.take();
        let handed_back = match session {
            Some(mut session) if finished && self.session_id.is_some() => {
                let typed = std::mem::take(&mut self.now().typed);
                let hand_back = self.hand_back(&mut session, typed);
                match tokio::time::timeout(HAND_BACK_WAIT, hand_back).await {
                    Ok(Ok(host)) => Some((session, host)),
                    // What they typed may still be on it.
                    Ok(Err(error)) => {
                        debug!(%error, "a page the person used could not be handed back");
                        None
                    }
                    Err(_) => {
                        debug!("a page the person used was not handed back in time");
                        None
                    }
                }
            }
            _ => None,
        };
        let session = match handed_back {
            Some((session, host)) => {
                if let (Some(session_id), Some(host)) = (self.session_id, host) {
                    give(session_id, host);
                }
                Some(session)
            }
            None => {
                self.close_target(self.page.target_id()).await;
                None
            }
        };
        let ending = match leaving {
            _ if session.is_some() => Ending::HandedBack,
            Leaving::Finished if self.session_id.is_some() => Ending::NotReturned,
            Leaving::Finished => Ending::Finished,
            Leaving::NotFinished => Ending::NotFinished,
            Leaving::Unused => Ending::LeftUnused,
        };
        // The final field can settle the picture policy during hand-back,
        // after the person has already seen the last view of this page.
        let agent_pictures_withheld = session.as_ref().is_some_and(|page| page.no_pictures);
        self.slot.return_from_person(session, idle).await;
        let site = self.now().site.clone();
        ClosedPage {
            page_id: self.page_id,
            id: self.id,
            session_id: self.session_id,
            site,
            ending,
            agent_pictures_withheld,
            open_for: self.opened.elapsed(),
            _leaving: told_first,
        }
    }

    /// Make the page the agent's again, keeping from it the passwords and codes
    /// the person typed. Gives the host of the page it is on.
    async fn hand_back(
        &self,
        session: &mut PageSession,
        typed: Typed,
    ) -> Result<Option<String>, CdpError> {
        if typed.anything() {
            hide(session, typed).await?;
        }
        {
            let mut drawing = self.drawing.lock().await;
            *drawing = AGENTS_SIZE;
            Self::set_size(&session.page, *drawing).await?;
        }
        session
            .page
            .execute(SetFocusEmulationEnabledParams::new(false))
            .await?;
        let address = session.page.url().await?.unwrap_or_default();
        session.refs.clear();
        session.told_boxes.clear();
        let mut gate = session.sites.lock().unwrap_or_else(|e| e.into_inner());
        gate.stopped.clear();
        gate.with_person = false;
        Ok(super::super::host_of(&address))
    }
}

/// What the person hid on the document they handed back, whose fields the
/// page may draw again.
pub(in super::super) struct HiddenOnDocument {
    document: LoaderId,
    pub(in super::super) on_original: bool,
    values: Vec<String>,
}

/// Keep the agent from what was `typed`: wherever the page's words hold it,
/// and in every filled field for a password or a code, since that may be too
/// short to look for in words.
async fn hide(session: &mut PageSession, typed: Typed) -> Result<(), CdpError> {
    session
        .page
        .execute(EnableAccessibilityParams::default())
        .await?;
    let main = main_document(&session.page).await?;
    let nodes = session
        .page
        .execute(GetFullAxTreeParams::builder().depth(100).build())
        .await?
        .result
        .nodes;
    let mut hidden = typed.finish();
    for (field, value) in filled_fields(&nodes) {
        let told = reading::field_told(&session.page, &main.id, field).await;
        if told.kind == FieldKind::Kept {
            hidden.found_in_field(&value, &told);
            keep_field(session, field).await;
        }
    }
    session.no_pictures |= hidden.unseen;
    {
        let mut gate = session.sites.lock().unwrap_or_else(|e| e.into_inner());
        for value in hidden.sought() {
            if !gate.typed_secrets.contains(value) {
                gate.typed_secrets.push(value.clone());
            }
        }
    }
    let mut values = hidden.into_values();
    if let Some(before) = session.hidden.take() {
        for value in before.values {
            if !values.contains(&value) {
                values.push(value);
            }
        }
    }
    session.hidden = Some(HiddenOnDocument {
        document: main.loader_id,
        on_original: true,
        values,
    });
    Ok(())
}

/// Keep the agent from fields among `nodes` that the page has drawn since it
/// was handed back and that hold what the person hid there: a digit of a code
/// in a box of its own is only known by its field.
pub(in super::super) async fn keep_fields_drawn_again(
    session: &mut PageSession,
    nodes: &[AxNode],
) -> Result<(), CdpError> {
    let Some(hidden) = &mut session.hidden else {
        return Ok(());
    };
    let main = main_document(&session.page).await?;
    // A website's Back button may restore the fields in a new document.
    // Keep their values for the lifetime of this page. Only the extra
    // restriction on pictures of unreadable frames ends with the document.
    hidden.on_original = main.loader_id == hidden.document;
    let mut again = Vec::new();
    for (field, value) in filled_fields(nodes) {
        if session.kept_fields.contains(&field) || !may_hold_one_of(&hidden.values, &value) {
            continue;
        }
        let told = reading::field_told(&session.page, &main.id, field).await;
        if told.kind == FieldKind::Kept && holds_one_of(&hidden.values, &value, &told) {
            again.push(field);
        }
    }
    for field in again {
        keep_field(session, field).await;
    }
    Ok(())
}

async fn keep_field(session: &mut PageSession, field: BackendNodeId) {
    session.kept_fields.insert(field);
    session.mask_ref_target(&filled_field(field)).await;
}

async fn main_document(page: &Page) -> Result<Frame, CdpError> {
    let tree = page.execute(GetFrameTreeParams::default()).await?;
    Ok(tree.result.frame_tree.frame.clone())
}

/// The fields among `nodes` that hold anything, with what each holds.
fn filled_fields(nodes: &[AxNode]) -> impl Iterator<Item = (BackendNodeId, String)> {
    nodes.iter().filter_map(|node| {
        let role = ax_value_string(node.role.as_ref())?;
        let field = matches!(
            role.as_str(),
            "textbox" | "searchbox" | "spinbutton" | "combobox"
        );
        let value = ax_value_string(node.value.as_ref())?;
        node.backend_dom_node_id
            .filter(|_| field && !value.is_empty())
            .map(|id| (id, value))
    })
}

/// The address that `page`, an error page of Chromium's, stands in for.
async fn failed_address(page: &Page) -> Result<Option<String>, CdpError> {
    Ok(main_document(page).await?.unreachable_url)
}

fn filled_field(backend_node_id: BackendNodeId) -> RefEntry {
    RefEntry {
        reference: String::new(),
        backend_node_id,
        selector: None,
        role: String::new(),
        name: String::new(),
    }
}

/// How the address of the page Chromium shows for one that did not open
/// starts.
const ERROR_PAGE: &str = "chrome-error:";

const ANSWER_FIRST: &str = "The page is showing a message. Answer that first.";
const CURSOR_MOVED: &str =
    "Typing stopped because the field lost the cursor. Check the page before you send the rest.";
const KEY_NOT_PRESSED: &str = "The page moved the cursor out of the field you typed in, so the key \
     was not pressed. Check the page before you press it again.";
const FIELD_GONE: &str =
    "The page no longer has the field this was typed for. Check the page and type it again.";
const PART_CHANGED: &str = "That part of the page has just changed. Check the page and try again.";
const NOT_ANSWERING: &str =
    "The page has not answered yet. Check what it shows before you try again.";
const NOT_TAKEN: &str =
    "The page did not take all of what you typed. Check the page, then type what is missing.";
const NOT_TAKEN_IN_TIME: &str = "The page is slow to answer, so the end of what you typed may or \
     may not have reached it. Check the page, then type what is missing.";
const MESSAGE_FIRST: &str = "The page showed a message before it had taken all of what you typed. \
     Answer it, then check the page and type what is missing.";
const WINDOW_CLOSED: &str = "The window closed before it had taken all of what you typed.";
const WINDOW_GONE: &str =
    "The window this was meant for has closed. Check the page before you go on.";
const WINDOW_STAYS: &str = "The window has not closed yet. Try again in a moment.";
const MESSAGE_BEFORE: &str =
    "The page showed a message before this was done. Answer it, then try again.";
const MESSAGE_CLOSED: &str = "That message had closed already. Check the page before you go on.";
const NO_ANSWER_TAKEN: &str =
    "The page did not confirm your answer. Check the page before you try again.";
const ANSWER_BEFORE_HANDING_BACK: &str =
    "The website is showing a message. Answer it before you hand the page back.";
const WINDOW_BEFORE_HANDING_BACK: &str = "The website has opened a window of its own. Finish with \
     it or close it, then hand the page back.";

fn pointer(kind: DispatchMouseEventType, x: f64, y: f64, down: bool) -> DispatchMouseEventParams {
    let mut event = DispatchMouseEventParams::new(kind.clone(), x, y);
    event.buttons = Some(i64::from(down));
    let moves = kind == DispatchMouseEventType::MouseMoved;
    if !moves {
        event.click_count = Some(1);
    }
    if !moves || down {
        event.button = Some(MouseButton::Left);
    }
    event
}

fn not_answering(error: CdpError) -> PersonPageError {
    debug!(%error, "the browser did not answer for a page the person is using");
    PersonPageError::BrowserStopped
}

fn site_of(address: &str) -> Option<String> {
    destination_of(address).map(|destination| destination.site)
}

/// Read what a person types as a website's address.
pub(super) fn web_address(typed: &str) -> Result<Url, PersonPageError> {
    let typed = typed.trim();
    let whole = if typed.contains("://") {
        typed.to_owned()
    } else {
        format!("https://{typed}")
    };
    Url::parse(&whole)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https") && url.host_str().is_some())
        .ok_or_else(|| {
            PersonPageError::Refused(
                "Enter the address of a website, such as https://example.org.".into(),
            )
        })
}

fn did_not_open(url: &Url, reason: Option<&str>) -> String {
    let host = url.host_str().unwrap_or("The page");
    match reason {
        None => format!("{host} did not open. Check the address, or try again later."),
        Some("net::ERR_NAME_NOT_RESOLVED") => {
            format!("There is no website at {host}. Check the address.")
        }
        // The page went elsewhere before this one opened, or sent a file.
        Some("net::ERR_ABORTED") => format!("{host} did not open a page."),
        Some(reason) => {
            format!("{host} did not open. Check the address, or try again later. ({reason})")
        }
    }
}

/// A name for what `view` shows, the same for as long as it shows the same.
fn stamp(view: &BrowserPageView) -> String {
    let mut hasher = DefaultHasher::new();
    // The picture is by far the largest part, and is hashed as it is.
    view.picture
        .as_ref()
        .map(|picture| (&picture.jpeg_base64, picture.width, picture.height))
        .hash(&mut hasher);
    let told = (
        &view.address,
        &view.title,
        &view.window,
        view.popup,
        view.agent_pictures_withheld,
        &view.parts,
        view.parts_missing,
        &view.dialog,
        &view.problem,
    );
    serde_json::to_string(&told)
        .expect("a view serialises")
        .hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_may_leave_out_its_scheme() {
        assert_eq!(
            web_address(" example.org/login ").unwrap().as_str(),
            "https://example.org/login"
        );
        assert_eq!(
            web_address("http://192.168.1.1").unwrap().as_str(),
            "http://192.168.1.1/"
        );
        for refused in ["", "file:///etc/passwd", "chrome://settings", "two words"] {
            assert!(
                matches!(web_address(refused), Err(PersonPageError::Refused(_))),
                "{refused}"
            );
        }
    }

    #[test]
    fn a_view_keeps_its_stamp_until_it_shows_something_else() {
        let view = BrowserPageView {
            stamp: String::new(),
            address: "https://example.org/".into(),
            title: "Example".into(),
            window: "page".into(),
            popup: false,
            agent_pictures_withheld: false,
            picture: Some(BrowserPagePicture {
                jpeg_base64: "AAAA".into(),
                width: 400,
                height: 600,
            }),
            parts: vec![],
            parts_missing: false,
            dialog: None,
            problem: None,
        };
        let same = view.clone();
        assert_eq!(stamp(&view), stamp(&same));
        let redrawn = BrowserPageView {
            picture: None,
            ..view.clone()
        };
        assert_ne!(stamp(&view), stamp(&redrawn));
        let told = BrowserPageView {
            problem: Some("No".into()),
            ..view.clone()
        };
        assert_ne!(stamp(&view), stamp(&told));
    }

    #[test]
    fn a_page_is_given_room_it_can_use() {
        let phone = Size::within_reason(390, 700, 3.0);
        assert_eq!((phone.width, phone.height, phone.scale), (390, 700, 2.0));
        let sliver = Size::within_reason(10, 10, 0.5);
        assert_eq!((sliver.width, sliver.height, sliver.scale), (280, 280, 1.0));
    }
}
