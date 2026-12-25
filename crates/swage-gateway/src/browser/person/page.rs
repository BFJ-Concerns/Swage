//! One page while the person uses it: what it shows them, and what they do
//! on it.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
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
    CaptureScreenshotFormat, CaptureScreenshotParams, DialogType, EventJavascriptDialogOpening,
    Frame, GetFrameTreeParams, GetNavigationHistoryParams, HandleJavaScriptDialogParams,
    NavigateParams, NavigateToHistoryEntryParams, ReloadParams,
};
use chromiumoxide::cdp::browser_protocol::target::{CloseTargetParams, TargetId};
use chromiumoxide::error::CdpError;
use futures::StreamExt;
use reqwest::Url;
use swage_protocol::client::browser_page::{
    BrowserPageDialog, BrowserPageDialogKind, BrowserPageInput, BrowserPagePicture,
    BrowserPageSummary, BrowserPageView, BrowserPointerPhase,
};
use tokio::sync::{Mutex, Notify};
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use tracing::debug;
use uuid::Uuid;

use super::super::render::{RefEntry, ax_value_string};
use super::super::session_pages::PageUse;
use super::super::{BrowserProcess, OwnPort, PageSession, SiteGate, destination_of};
use super::PersonPageError;
use super::reading::{self, Act, CursorField, FieldKind, Next, Reading};
use super::typing::{self, Modifiers, Typed, Typing, holds_one_of};

/// How long a view waits for the page to change before it is answered with
/// the page as it was.
const VIEW_WAIT: Duration = Duration::from_secs(20);
/// How soon a page is looked at again while the person is doing something on
/// it, and while they are not.
const LOOK_AGAIN_AT_ONCE: Duration = Duration::from_millis(120);
const LOOK_AGAIN: Duration = Duration::from_millis(600);
/// How long after an input the page is watched closely.
const CLOSE_WATCH: Duration = Duration::from_secs(3);
/// How long a page has to draw itself, and to take one input.
const ANSWER_WAIT: Duration = Duration::from_secs(5);
/// How long each request for a picture has, within [`ANSWER_WAIT`]. The
/// browser never answers one that a page left for another address part-way
/// through, and answers the next as usual.
const DRAW_WAITS: [Duration; 3] = [
    Duration::from_millis(600),
    Duration::from_millis(1500),
    Duration::from_millis(2500),
];
/// The size the browser gives every page an agent uses, which it has again
/// when it is handed back.
const AGENTS_SIZE: Size = Size {
    width: 800,
    height: 600,
    scale: 1.0,
};

/// The room a page lays itself out in.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Size {
    width: u32,
    height: u32,
    scale: f64,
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
    pub(super) session_id: Option<Uuid>,
    opened_at: chrono::DateTime<chrono::Utc>,
    opened: Instant,
    process: Arc<BrowserProcess>,
    own_port: OwnPort,
    /// The slot the page came from, and goes back to.
    slot: PageUse,
    page: Page,
    gate: Arc<std::sync::Mutex<SiteGate>>,
    /// What the agent's calls use of the page, until it is handed back.
    session: Mutex<Option<PageSession>>,
    /// Held while inputs are carried out, so that two requests' never mix.
    acting: Mutex<()>,
    /// Held while the browser draws a page, sets its size or takes a pointer
    /// to it. The browser gives a page another scale while it draws it, and
    /// then puts back the size the page had. A pointer that came meanwhile
    /// would miss, and a size set meanwhile would be undone.
    drawing: Arc<Mutex<()>>,
    now: std::sync::Mutex<Now>,
    changed: Notify,
    closed: CancellationToken,
}

/// How the page stands.
struct Now {
    size: Size,
    /// The windows the page has opened, newest last, which is on top.
    popups: Vec<Page>,
    dialogs: HashMap<TargetId, BrowserPageDialog>,
    /// Hears each page's dialogs, for as long as it is kept.
    listening: HashMap<TargetId, AbortOnDropHandle<()>>,
    /// The address being opened.
    opening: Option<AbortOnDropHandle<()>>,
    typed: Typed,
    /// Whether the pointer's button is down.
    pressed: bool,
    title: String,
    site: Option<String>,
    problem: Option<String>,
    last_input: Instant,
    last_view: Instant,
}

/// How a page the person used was closed.
pub(crate) struct ClosedPage {
    pub(crate) id: Uuid,
    pub(crate) session_id: Option<Uuid>,
    pub(crate) site: Option<String>,
    pub(crate) finished: bool,
    pub(crate) open_for: Duration,
    /// Whether the conversation's agent has the page again.
    pub(super) handed_back: bool,
}

impl PersonPage {
    /// Give the person `session`'s page, taken from `slot`.
    pub(super) async fn begin(
        session_id: Option<Uuid>,
        slot: PageUse,
        session: PageSession,
        process: Arc<BrowserProcess>,
        own_port: OwnPort,
    ) -> Arc<Self> {
        session.release_unfinished_navigation().await;
        let now = Instant::now();
        let person = Arc::new(Self {
            id: Uuid::new_v4(),
            session_id,
            opened_at: chrono::Utc::now(),
            opened: now,
            process,
            own_port,
            slot,
            page: session.page.clone(),
            gate: Arc::clone(&session.sites),
            session: Mutex::new(Some(session)),
            acting: Mutex::new(()),
            drawing: Arc::default(),
            now: std::sync::Mutex::new(Now {
                size: AGENTS_SIZE,
                popups: Vec::new(),
                dialogs: HashMap::new(),
                listening: HashMap::new(),
                opening: None,
                typed: Typed::default(),
                pressed: false,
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
        if let Err(error) = person.take_up(&person.page).await {
            debug!(%error, "a page could not be set up for the person");
        }
        if let Ok(Some(address)) = person.page.url().await {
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

    /// Set up `page`, or a window it opened, for the person.
    async fn take_up(self: &Arc<Self>, page: &Page) -> Result<(), CdpError> {
        let mut dialogs = page
            .event_listener::<EventJavascriptDialogOpening>()
            .await?;
        let person = Arc::downgrade(self);
        let target = page.target_id().clone();
        let listening = tokio::spawn(async move {
            while let Some(dialog) = dialogs.next().await {
                let Some(person) = person.upgrade() else {
                    break;
                };
                person
                    .now()
                    .dialogs
                    .insert(target.clone(), dialog_shown(&dialog));
                person.changed.notify_waiters();
            }
        });
        self.now()
            .listening
            .insert(page.target_id().clone(), AbortOnDropHandle::new(listening));
        self.lay_out(page).await?;
        // The page is in no window, and so in none that has the focus. Without
        // this it draws no cursor and may ignore what is typed.
        page.execute(SetFocusEmulationEnabledParams::new(true))
            .await
            .map(drop)
    }

    /// The page the person sees: the newest window the page has opened, as a
    /// site's sign-in through another often does, or the page itself.
    async fn on_top(self: &Arc<Self>) -> Result<Page, CdpError> {
        let open = self.process.browser.read().await.pages().await?;
        let mut opened = Vec::new();
        {
            let mut now = self.now();
            now.popups.retain(|popup| {
                open.iter()
                    .any(|page| page.target_id() == popup.target_id())
            });
            for page in &open {
                let ours = page.opener_id().as_ref().is_some_and(|opener| {
                    opener == self.page.target_id()
                        || now.popups.iter().any(|popup| popup.target_id() == opener)
                });
                let known = page.target_id() == self.page.target_id()
                    || now
                        .popups
                        .iter()
                        .any(|popup| popup.target_id() == page.target_id());
                if ours && !known {
                    now.popups.push(page.clone());
                    opened.push(page.clone());
                }
            }
        }
        for page in opened {
            if let Err(error) = self.take_up(&page).await {
                debug!(%error, "a window a page opened could not be set up");
            }
        }
        Ok(self.now().popups.last().unwrap_or(&self.page).clone())
    }

    fn dialog_on(&self, page: &Page) -> Option<BrowserPageDialog> {
        self.now().dialogs.get(page.target_id()).cloned()
    }

    /// Resolves when `page` is showing a dialog, which holds up everything
    /// else asked of it.
    async fn dialog_opens(&self, page: &Page) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.dialog_on(page).is_some() {
                return;
            }
            changed.await;
        }
    }

    /// Wait for `page` to answer `command`, for as long as it may be able to.
    /// A page that is gone, or that a dialog holds up, leaves no answer.
    async fn answer<T>(
        &self,
        page: &Page,
        command: impl Future<Output = Result<T, CdpError>>,
    ) -> Option<T> {
        tokio::select! {
            biased;
            answered = command => match answered {
                Ok(answer) => Some(answer),
                Err(error) => {
                    debug!(%error, "a page the person is using did not take a command");
                    None
                }
            },
            () = self.dialog_opens(page) => None,
            () = tokio::time::sleep(ANSWER_WAIT) => None,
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
                }
            }
        })
        .await
    }

    async fn look(self: &Arc<Self>) -> Result<BrowserPageView, PersonPageError> {
        let page = self.on_top().await.map_err(not_answering)?;
        let address = page.url().await.map_err(not_answering)?.unwrap_or_default();
        let (picture, read) = match self.dialog_on(&page) {
            Some(_) => (None, None),
            None => tokio::join!(
                self.answer(&page, self.draw(&page)),
                self.answer(&page, reading::read(&page))
            ),
        };
        let (title, dialog, problem) = {
            let mut now = self.now();
            now.site = site_of(&address);
            if let Some(read) = &read {
                now.title.clone_from(&read.title);
            }
            (
                now.title.clone(),
                now.dialogs.get(page.target_id()).cloned(),
                now.problem.clone(),
            )
        };
        let Reading {
            parts,
            parts_missing,
            ..
        } = read.unwrap_or_default();
        let mut view = BrowserPageView {
            stamp: String::new(),
            address,
            title,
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

    async fn draw(&self, page: &Page) -> Result<BrowserPagePicture, CdpError> {
        let drawing = Arc::clone(&self.drawing).lock_owned().await;
        let Size { width, height, .. } = self.now().size;
        let page = page.clone();
        // The browser goes on drawing though nobody waits for the picture, so
        // the turn lasts until it has answered.
        let jpeg = tokio::spawn(async move {
            let _drawing = drawing;
            for wait in DRAW_WAITS {
                let picture = page.screenshot(
                    CaptureScreenshotParams::builder()
                        .format(CaptureScreenshotFormat::Jpeg)
                        .quality(70)
                        .optimize_for_speed(true)
                        .build(),
                );
                if let Ok(picture) = tokio::time::timeout(wait, picture).await {
                    return picture;
                }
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
        let _still = self.drawing.lock().await;
        let size = self.now().size;
        page.execute(SetDeviceMetricsOverrideParams::new(
            size.width,
            size.height,
            size.scale,
            false,
        ))
        .await
        .map(drop)
    }

    /// Carry out `inputs` in order. One that cannot be done ends them there.
    pub(crate) async fn act(
        self: &Arc<Self>,
        inputs: Vec<BrowserPageInput>,
    ) -> Result<(), PersonPageError> {
        let _acting = self.acting.lock().await;
        self.while_open(async {
            for input in inputs {
                let done = self.act_on_one(input).await;
                self.now().last_input = Instant::now();
                self.changed.notify_waiters();
                done?;
            }
            Ok(())
        })
        .await
    }

    async fn act_on_one(self: &Arc<Self>, input: BrowserPageInput) -> Result<(), PersonPageError> {
        let page = self.on_top().await.map_err(not_answering)?;
        let waits_for_answer = !matches!(
            input,
            BrowserPageInput::AnswerDialog { .. }
                | BrowserPageInput::ClosePopup
                | BrowserPageInput::Resize { .. }
        );
        if waits_for_answer && self.dialog_on(&page).is_some() {
            return Err(PersonPageError::Refused(
                "The page is showing a message. Answer that first.".into(),
            ));
        }
        // What is typed next goes somewhere else, unless this types too.
        if !matches!(
            input,
            BrowserPageInput::Text { .. }
                | BrowserPageInput::Key { .. }
                | BrowserPageInput::Resize { .. }
        ) {
            self.leave_off_typing(&page).await;
        }
        match input {
            BrowserPageInput::Pointer { phase, x, y } => self.point(&page, phase, x, y).await,
            BrowserPageInput::Scroll { x, y, across, down } => {
                let mut wheel =
                    DispatchMouseEventParams::new(DispatchMouseEventType::MouseWheel, x, y);
                wheel.delta_x = Some(across);
                wheel.delta_y = Some(down);
                self.point_at(&page, wheel).await;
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
            BrowserPageInput::Text { text } => self.type_text(&page, &text).await?,
            BrowserPageInput::Press { reference } => {
                self.use_part(&page, &reference, Act::Press).await?;
            }
            BrowserPageInput::Fill { reference, text } => {
                self.use_part(&page, &reference, Act::Fill(&text)).await?;
                self.leave_off_typing(&page).await;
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
            BrowserPageInput::Back => self.go_back(&page).await,
            BrowserPageInput::Reload => {
                self.answer(&page, page.execute(ReloadParams::default()))
                    .await;
            }
            BrowserPageInput::ClosePopup => {
                if page.target_id() != self.page.target_id() {
                    self.close_target(&page).await;
                }
            }
            BrowserPageInput::AnswerDialog { accept, text } => {
                self.answer_dialog(&page, accept, text).await;
            }
            BrowserPageInput::Resize {
                width,
                height,
                scale,
            } => {
                let size = Size::within_reason(width, height, scale);
                let popups = {
                    let mut now = self.now();
                    now.size = size;
                    now.popups.clone()
                };
                for page in std::iter::once(&self.page).chain(&popups) {
                    self.answer(page, self.lay_out(page)).await;
                }
            }
        }
        Ok(())
    }

    async fn point(&self, page: &Page, phase: BrowserPointerPhase, x: f64, y: f64) {
        let pressed = {
            let mut now = self.now();
            match phase {
                BrowserPointerPhase::Down => now.pressed = true,
                BrowserPointerPhase::Up => now.pressed = false,
                BrowserPointerPhase::Move => {}
            }
            now.pressed
        };
        let event = |kind| {
            let mut event = DispatchMouseEventParams::new(kind, x, y);
            event.buttons = Some(i64::from(pressed));
            event
        };
        if phase == BrowserPointerPhase::Down {
            // A page expects a pointer to arrive before it presses.
            let mut arrive = event(DispatchMouseEventType::MouseMoved);
            arrive.buttons = Some(0);
            self.point_at(page, arrive).await;
        }
        let mut event = event(match phase {
            BrowserPointerPhase::Down => DispatchMouseEventType::MousePressed,
            BrowserPointerPhase::Move => DispatchMouseEventType::MouseMoved,
            BrowserPointerPhase::Up => DispatchMouseEventType::MouseReleased,
        });
        if phase != BrowserPointerPhase::Move {
            event.click_count = Some(1);
        }
        if phase != BrowserPointerPhase::Move || pressed {
            event.button = Some(MouseButton::Left);
        }
        self.point_at(page, event).await;
    }

    async fn point_at(&self, page: &Page, event: DispatchMouseEventParams) {
        self.answer(page, async {
            let _still = self.drawing.lock().await;
            page.execute(event).await
        })
        .await;
    }

    async fn key(
        &self,
        page: &Page,
        name: &str,
        modifiers: Modifiers,
    ) -> Result<(), PersonPageError> {
        if name.chars().count() == 1 && !modifiers.command() {
            return self.type_text(page, name).await;
        }
        let key = typing::key(name).ok_or_else(|| {
            PersonPageError::Refused("That key can't be sent to the page.".into())
        })?;
        let rubs_out = name == "Backspace" && !modifiers.command();
        if rubs_out {
            self.now().typed.rub_out();
        } else {
            self.leave_off_typing(page).await;
        }
        self.answer(page, typing::press(page, key, modifiers)).await;
        if name == "Delete" || modifiers.command() {
            self.now().typed.may_have_changed();
        }
        Ok(())
    }

    /// Type `text` where the page's cursor is. An error is one of the page
    /// not having taken all of it.
    async fn type_text(&self, page: &Page, text: &str) -> Result<(), PersonPageError> {
        let before = self.cursor_field(page).await;
        self.now().typed.add(text, &before);
        let taken = tokio::select! {
            biased;
            typed = typing::type_on(page, Typing::of(text)) => typed
                .inspect_err(|error| debug!(%error, "a page did not take what was typed"))
                .is_ok(),
            // The page took it, and answered with a message.
            () = self.dialog_opens(page) => true,
            () = tokio::time::sleep(ANSWER_WAIT) => false,
        };
        // The page may have moved the cursor on part-way.
        if before.kind == FieldKind::Open {
            let after = self.cursor_field(page).await;
            if after.kind == FieldKind::Kept {
                self.now().typed.add(text, &after);
            }
        }
        // A window can close on the last character of a code.
        if taken || self.has_closed(page).await {
            return Ok(());
        }
        Err(PersonPageError::Refused(
            "The page did not take all of what you typed. Check the page and try again.".into(),
        ))
    }

    /// Whether `page` is no longer among those the browser has open.
    async fn has_closed(&self, page: &Page) -> bool {
        self.process
            .browser
            .read()
            .await
            .pages()
            .await
            .is_ok_and(|open| open.iter().all(|one| one.target_id() != page.target_id()))
    }

    async fn cursor_field(&self, page: &Page) -> CursorField {
        self.answer(page, reading::cursor_field(page))
            .await
            .unwrap_or(CursorField::UNTOLD)
    }

    /// The person is about to do something other than type on. What the keys
    /// they pressed came to is read from the field while it is still there: a
    /// password they went back into to put right is none of the runs they
    /// typed.
    async fn leave_off_typing(&self, page: &Page) {
        // A page showing a message tells nothing until that is answered.
        let read = self.dialog_on(page).is_none() && self.now().typed.take_changed();
        let held = if read {
            self.cursor_field(page).await.kept
        } else {
            None
        };
        let mut now = self.now();
        if let Some(held) = held {
            now.typed.held(&held);
        }
        now.typed.end_run();
    }

    async fn use_part(
        &self,
        page: &Page,
        reference: &str,
        act: Act<'_>,
    ) -> Result<(), PersonPageError> {
        let text = match act {
            Act::Fill(text) => text,
            Act::Press | Act::Choose(_) => "",
        };
        let next = tokio::select! {
            biased;
            next = reading::act(page, reference, act) => next.unwrap_or_else(|error| {
                debug!(%error, "a control on a page the person is using could not be reached");
                Next::Gone
            }),
            // The control took it, and the page answered with a message.
            () = self.dialog_opens(page) => Next::Done,
        };
        let key = match next {
            Next::Done => return Ok(()),
            Next::Gone => {
                return Err(PersonPageError::Refused(
                    "That part of the page has just changed. Check the page and try again.".into(),
                ));
            }
            Next::Type if !text.is_empty() => {
                return self.type_text(page, text).await;
            }
            // Nothing replaces what is selected.
            Next::Type => "Delete",
            Next::Key(key) => key,
        };
        let key = typing::key(key).expect("the keyboard has its named keys");
        self.answer(page, typing::press(page, key, Modifiers::default()))
            .await;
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
        let popups = {
            let mut now = self.now();
            now.problem = None;
            now.opening = None;
            now.popups.clone()
        };
        for popup in popups {
            self.close_target(&popup).await;
        }
        if let Some(session) = self.session.lock().await.as_ref() {
            session.release_unfinished_navigation().await;
        }
        self.gate().unfinished_navigation = true;
        let person = Arc::downgrade(self);
        let page = self.page.clone();
        let opening = tokio::spawn(async move {
            let went = page.goto(NavigateParams::new(url.as_str())).await;
            let Some(person) = person.upgrade() else {
                return;
            };
            person.gate().unfinished_navigation = false;
            if let Err(CdpError::ChromeMessage(reason)) = went {
                person.now().problem = Some(did_not_open(&url, &reason));
                person.changed.notify_waiters();
            }
        });
        self.now().opening = Some(AbortOnDropHandle::new(opening));
    }

    async fn go_back(&self, page: &Page) {
        let Some(history) = self
            .answer(page, page.execute(GetNavigationHistoryParams::default()))
            .await
        else {
            return;
        };
        let before = usize::try_from(history.result.current_index)
            .ok()
            .and_then(|current| current.checked_sub(1))
            .and_then(|before| history.result.entries.get(before))
            // Every page starts empty, which is nowhere to go back to.
            .filter(|entry| entry.url != "about:blank");
        if let Some(before) = before {
            self.answer(
                page,
                page.execute(NavigateToHistoryEntryParams::new(before.id)),
            )
            .await;
        }
    }

    async fn answer_dialog(&self, page: &Page, accept: bool, text: Option<String>) {
        if self.now().dialogs.remove(page.target_id()).is_none() {
            return;
        }
        if let Some(text) = &text {
            let mut now = self.now();
            // A message does not say what it wants the text for.
            now.typed.add(text, &CursorField::UNTOLD);
            now.typed.end_run();
        }
        let mut answer = HandleJavaScriptDialogParams::new(accept);
        answer.prompt_text = text;
        self.answer(page, page.execute(answer)).await;
    }

    /// Close `page` whatever it would say to being left.
    async fn close_target(&self, page: &Page) {
        let target = page.target_id().clone();
        let close = async {
            self.process
                .browser
                .read()
                .await
                .execute(CloseTargetParams::new(target.clone()))
                .await
        };
        match tokio::time::timeout(ANSWER_WAIT, close).await {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => debug!(%error, "a page the person used could not be closed"),
            Err(_) => debug!("a page the person used did not close in time"),
        }
        let mut now = self.now();
        now.popups.retain(|popup| *popup.target_id() != target);
        now.dialogs.remove(&target);
        now.listening.remove(&target);
    }

    /// End the person's use of the page. One they finished with goes back to
    /// the conversation it came from, without the passwords and codes they
    /// typed; any other closes.
    /// `give` is told the host a page goes back on, before any call of the
    /// agent's can reach it.
    pub(super) async fn close(
        self: &Arc<Self>,
        finished: bool,
        idle: Duration,
        give: impl FnOnce(Uuid, String),
    ) -> ClosedPage {
        self.closed.cancel();
        let _acting = self.acting.lock().await;
        self.answer_dialog(&self.page, false, None).await;
        if finished && let Ok(page) = self.on_top().await {
            self.leave_off_typing(&page).await;
        }
        let popups = {
            let mut now = self.now();
            now.opening = None;
            now.popups.clone()
        };
        for popup in popups {
            self.close_target(&popup).await;
        }
        let session = self.session.lock().await.take();
        let handed_back = match session {
            Some(mut session) if finished && self.session_id.is_some() => {
                let typed = std::mem::take(&mut self.now().typed);
                match self.hand_back(&mut session, typed).await {
                    Ok(host) => Some((session, host)),
                    // What they typed may still be on it.
                    Err(error) => {
                        debug!(%error, "a page the person used could not be handed back");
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
                self.close_target(&self.page).await;
                None
            }
        };
        let handed_back = session.is_some();
        self.slot.return_from_person(session, idle).await;
        let site = self.now().site.clone();
        ClosedPage {
            id: self.id,
            session_id: self.session_id,
            site,
            finished,
            open_for: self.opened.elapsed(),
            handed_back,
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
        self.now().size = AGENTS_SIZE;
        self.lay_out(&session.page).await?;
        session
            .page
            .execute(SetFocusEmulationEnabledParams::new(false))
            .await?;
        let address = session.page.url().await?.unwrap_or_default();
        session.refs.clear();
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
        if reading::field_told(&session.page, &main.id, field)
            .await
            .kind
            == FieldKind::Kept
        {
            hidden.found_in_field(&value);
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
    if let Some(before) = session.hidden.take()
        && before.document == main.loader_id
    {
        values.extend(before.values);
    }
    session.hidden = Some(HiddenOnDocument {
        document: main.loader_id,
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
    let Some(hidden) = &session.hidden else {
        return Ok(());
    };
    let main = main_document(&session.page).await?;
    if main.loader_id != hidden.document {
        session.hidden = None;
        return Ok(());
    }
    let mut again = Vec::new();
    for (field, value) in filled_fields(nodes) {
        if session.masked_backend_nodes.contains(&field) {
            continue;
        }
        let told = reading::field_told(&session.page, &main.id, field).await;
        if told.kind == FieldKind::Kept && holds_one_of(&hidden.values, &value, told.room) {
            again.push(field);
        }
    }
    for field in again {
        keep_field(session, field).await;
    }
    Ok(())
}

async fn keep_field(session: &mut PageSession, field: BackendNodeId) {
    session.mask_ref_target(&filled_field(field)).await;
    session.kept_fields.insert(field);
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

fn filled_field(backend_node_id: BackendNodeId) -> RefEntry {
    RefEntry {
        reference: String::new(),
        backend_node_id,
        selector: None,
        role: String::new(),
        name: String::new(),
    }
}

fn not_answering(error: CdpError) -> PersonPageError {
    debug!(%error, "the browser did not answer for a page the person is using");
    PersonPageError::BrowserStopped
}

fn dialog_shown(dialog: &EventJavascriptDialogOpening) -> BrowserPageDialog {
    BrowserPageDialog {
        kind: match dialog.r#type {
            DialogType::Alert => BrowserPageDialogKind::Alert,
            DialogType::Confirm => BrowserPageDialogKind::Confirm,
            DialogType::Prompt => BrowserPageDialogKind::Prompt,
            DialogType::Beforeunload => BrowserPageDialogKind::Leaving,
        },
        message: dialog.message.clone(),
        suggestion: dialog
            .default_prompt
            .clone()
            .filter(|suggestion| !suggestion.is_empty()),
    }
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

fn did_not_open(url: &Url, reason: &str) -> String {
    let host = url.host_str().unwrap_or("The page");
    match reason {
        "net::ERR_NAME_NOT_RESOLVED" => {
            format!("There is no website at {host}. Check the address.")
        }
        // The page went elsewhere before this one opened, or sent a file.
        "net::ERR_ABORTED" => format!("{host} did not open a page."),
        _ => format!("{host} did not open. Check the address, or try again later. ({reason})"),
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
        view.popup,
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
            popup: false,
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
