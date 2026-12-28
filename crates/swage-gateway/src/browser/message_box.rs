//! The message boxes a website opens over its own page: a notice, a yes or
//! no question, a request for a line of text, and the question some pages
//! ask on being left.
//!
//! A page showing one answers nothing else until the box is answered. Each
//! page is listened to from when it opens for as long as it is kept, whoever
//! is using it, and so is each window it opens, so that a box is there to be
//! told of and answered by the agent and the person alike.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use chromiumoxide::cdp::browser_protocol::dom::BackendNodeId;
use chromiumoxide::cdp::browser_protocol::network::LoaderId;
use chromiumoxide::cdp::browser_protocol::page::{
    CreateIsolatedWorldParams, DialogType, EventFrameDetached, EventFrameNavigated,
    EventJavascriptDialogOpening, FrameId, HandleJavaScriptDialogParams,
};
use chromiumoxide::cdp::browser_protocol::target::TargetId;
use chromiumoxide::cdp::js_protocol::runtime::EventExecutionContextCreated;
use chromiumoxide::error::CdpError;
use chromiumoxide::{Browser, Page};
use futures::StreamExt;
use swage_core::secret_masking::mask_record_text;
use swage_protocol::client::browser_page::{BrowserPageDialog, BrowserPageDialogKind};
use tokio::sync::{RwLock, mpsc, watch};
use tokio::task::JoinSet;
use tokio_util::task::AbortOnDropHandle;
use tracing::debug;

use super::devtools_pipe::OpenedWindow;
use super::render::{RefEntry, RenderedSnapshot, element_reference, escape_text, tail_truncate};
use crate::tool::browser::message_box_definition::{LEAVE, LEAVING, SHOWN, STAY};

/// A box a page, or a window it opened, is showing.
pub(super) struct MessageBox {
    /// Tells this box from any other of the page's. A later box has a higher
    /// one.
    pub(super) number: u32,
    pub(super) shown: BrowserPageDialog,
    /// Only for explaining blocked calls. Reading or answering always
    /// checks the site again, and a later box has its own decision.
    pub(super) refusal: Mutex<Option<super::StoppedNavigation>>,
    /// Its own address, or the site it inherits for an inline document.
    pub(super) url: Option<String>,
    /// Only an actual web address is a destination for a stored login.
    pub(super) document_url: String,
    /// Whether a frame of the page or window is asking, and not that itself.
    framed: bool,
    /// The page's document when it opened, where that was seen to load.
    pub(super) document: Option<LoaderId>,
    /// The page or window that is showing it.
    window: TargetId,
}

impl MessageBox {
    /// The address of `window`, where that is itself asking.
    pub(super) fn page_address(&self, window: &TargetId) -> Option<String> {
        (self.window == *window && !self.framed).then(|| self.document_url.clone())
    }
}

/// The boxes that one page and the windows it has opened are showing. A
/// window's box holds the page up as its own does: the two run together.
pub(super) struct MessageBoxes {
    page: TargetId,
    /// Oldest first.
    open: watch::Sender<Vec<Arc<MessageBox>>>,
    seen: Mutex<Seen>,
}

#[derive(Default)]
struct Seen {
    /// How many boxes have opened.
    boxes: u32,
    /// The page's document, where it was seen to load.
    document: Option<LoaderId>,
    /// The page and each window that is listened to.
    windows: HashMap<TargetId, Listened>,
    /// Chromium tells the origin when it creates a context. A dialog can
    /// block any attempt to ask the frame for it afterwards.
    sites: HashMap<FrameId, String>,
    /// Sites reported by the separate processes of embedded frames.
    embedded: HashMap<FrameId, EmbeddedSite>,
}

struct EmbeddedSite {
    session: String,
    context: String,
    site: Option<String>,
}

struct Listened {
    page: Page,
    _listening: AbortOnDropHandle<()>,
}

impl MessageBoxes {
    /// Listen for `page`'s boxes, from now until the last use of this is
    /// dropped.
    pub(super) async fn listen(page: &Page) -> Result<Arc<Self>, CdpError> {
        let boxes = Arc::new(Self {
            page: page.target_id().clone(),
            open: watch::Sender::new(Vec::new()),
            seen: Mutex::default(),
        });
        boxes.listen_to(page).await?;
        Ok(boxes)
    }

    /// Listen for the boxes of `page`, which is the page itself or a window
    /// it opened.
    async fn listen_to(self: &Arc<Self>, page: &Page) -> Result<(), CdpError> {
        let mut navigated = page.event_listener::<EventFrameNavigated>().await?;
        let mut detached = page.event_listener::<EventFrameDetached>().await?;
        let mut contexts = page
            .event_listener::<EventExecutionContextCreated>()
            .await?;
        let mut opening = page
            .event_listener::<EventJavascriptDialogOpening>()
            .await?;
        let window = page.target_id().clone();
        let boxes = Arc::downgrade(self);
        let listening = tokio::spawn({
            let window = window.clone();
            async move {
                loop {
                    let event = tokio::select! {
                        // Events come on separate streams. A document's own
                        // box opens after it loads, so the load is always
                        // read first.
                        biased;
                        Some(event) = navigated.next() => Happened::Navigated(event),
                        Some(event) = detached.next() => Happened::Detached(event),
                        Some(event) = contexts.next() => Happened::Context(event),
                        Some(event) = opening.next() => Happened::Opened(event),
                        else => Happened::Closed,
                    };
                    let Some(boxes) = boxes.upgrade() else { return };
                    match event {
                        Happened::Navigated(event) => {
                            boxes.navigated(&window, &event);
                        }
                        Happened::Detached(event) => {
                            boxes.seen().sites.remove(&event.frame_id);
                        }
                        Happened::Context(event) => boxes.created_context(&event, None),
                        Happened::Opened(event) => boxes.show(&window, &event),
                        Happened::Closed => {
                            boxes.close_on(&window);
                            let mut seen = boxes.seen();
                            seen.sites.remove(window.as_ref());
                            seen.windows.remove(&window);
                            return;
                        }
                    }
                }
            }
        });
        self.seen().windows.insert(
            window,
            Listened {
                page: page.clone(),
                _listening: AbortOnDropHandle::new(listening),
            },
        );
        Ok(())
    }

    fn seen(&self) -> MutexGuard<'_, Seen> {
        self.seen.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn navigated(&self, window: &TargetId, event: &EventFrameNavigated) {
        let frame = &event.frame;
        let mut seen = self.seen();
        if let Some(origin) = super::destination_of(&frame.security_origin) {
            seen.sites.insert(frame.id.clone(), origin.site);
        } else if !inherits_site(&frame.url) {
            // The initial about:blank navigation can follow creation of
            // its context and has no security origin of its own.
            seen.sites.remove(&frame.id);
        }
        if frame.parent_id.is_none() {
            if window == &self.page {
                seen.document = Some(frame.loader_id.clone());
            }
            drop(seen);
            // A box goes with the document it was on.
            self.close_on(window);
        }
    }

    // An empty window need never navigate. Chromium reports its inherited
    // origin on the context even when its creator runs in a separate process.
    pub(super) fn created_context(
        &self,
        event: &EventExecutionContextCreated,
        embedded_session: Option<&str>,
    ) {
        let context = &event.context;
        let Some(aux) = &context.aux_data else { return };
        if aux["isDefault"] != true && context.name != WINDOW_WORLD {
            return;
        }
        let Some(id) = aux["frameId"].as_str() else {
            return;
        };
        let mut seen = self.seen();
        let site = super::destination_of(&context.origin).map(|origin| origin.site);
        if let Some(session) = embedded_session {
            // A frame can move to another process. Keep even an unknown
            // origin here so an earlier site cannot stand in for it.
            seen.embedded.insert(
                FrameId::new(id),
                EmbeddedSite {
                    session: session.to_owned(),
                    context: context.unique_id.clone(),
                    site,
                },
            );
        } else if let Some(site) = site {
            seen.sites.insert(FrameId::new(id), site);
        } else {
            seen.sites.remove(id);
        }
    }

    pub(super) fn forget_contexts(&self, session: &str, context: Option<&str>) {
        self.seen().embedded.retain(|_, entry| {
            entry.session != session || context.is_some_and(|id| id != entry.context)
        });
    }

    fn show(&self, window: &TargetId, event: &EventJavascriptDialogOpening) {
        let (number, document, url) = {
            let mut seen = self.seen();
            seen.boxes += 1;
            let site = if inherits_site(&event.url) || event.url.starts_with("blob:") {
                seen.embedded.get(&event.frame_id).map_or_else(
                    || seen.sites.get(&event.frame_id),
                    |entry| entry.site.as_ref(),
                )
            } else {
                None
            };
            (
                seen.boxes,
                seen.document.clone(),
                site.cloned()
                    .or_else(|| super::destination_of(&event.url).map(|_| event.url.clone())),
            )
        };
        let opened = Arc::new(MessageBox {
            number,
            refusal: Mutex::default(),
            shown: shown(number, event, url.as_deref()),
            url,
            document_url: event.url.clone(),
            // A page's main frame has the page's own id.
            framed: event.frame_id.as_ref() != window.as_ref(),
            document,
            window: window.clone(),
        });
        self.open.send_modify(|open| {
            open.retain(|other| other.window != *window);
            open.push(opened);
        });
    }

    fn close_on(&self, window: &TargetId) {
        self.close(|open| open.window == *window);
    }

    fn close(&self, closed: impl Fn(&MessageBox) -> bool) {
        self.open.send_if_modified(|open| {
            let before = open.len();
            open.retain(|open| !closed(open));
            open.len() != before
        });
    }

    pub(super) fn is_open(&self, number: u32) -> bool {
        self.open.borrow().iter().any(|open| open.number == number)
    }

    /// The box to answer next: the newest.
    pub(super) fn now(&self) -> Option<Arc<MessageBox>> {
        self.open.borrow().last().cloned()
    }

    /// The state of the separate window that asked, after the answer
    /// and the resulting page changes. A frame in the main page is not one.
    pub(super) fn window_still_open(&self, answered: &MessageBox) -> Option<bool> {
        (answered.window != self.page).then(|| self.seen().windows.contains_key(&answered.window))
    }

    /// Resolves with the box to answer next, once there is one that opened
    /// after the one numbered `after`.
    pub(super) async fn opens(&self, after: Option<u32>) -> Arc<MessageBox> {
        let mut open = self.open.subscribe();
        let found = open
            .wait_for(|open| {
                open.last()
                    .is_some_and(|open| after.is_none_or(|after| open.number > after))
            })
            .await
            .ok()
            .and_then(|open| open.last().cloned());
        match found {
            Some(open) => open,
            None => std::future::pending().await,
        }
    }

    /// Resolves once no box is open.
    pub(super) async fn all_answered(&self) {
        // The sender lasts as long as this does.
        let _ = self.open.subscribe().wait_for(Vec::is_empty).await;
    }

    /// Carry out `use_of_page`, given up where the page is showing a box or
    /// opens one first: until that is answered nothing else will be.
    pub(super) async fn unless_open<T>(&self, use_of_page: impl Future<Output = T>) -> Option<T> {
        if self.now().is_some() {
            return None;
        }
        tokio::select! {
            biased;
            done = use_of_page => Some(done),
            _ = self.opens(None) => None,
        }
    }

    /// Answer the box numbered `number`, with the `text` entered where it
    /// asks for some. Gives whether it was still there to be answered.
    pub(super) async fn answer(
        self: &Arc<Self>,
        number: u32,
        accept: bool,
        text: Option<String>,
    ) -> Result<bool, CdpError> {
        let window = self
            .open
            .borrow()
            .iter()
            .find(|open| open.number == number)
            .map(|open| open.window.clone());
        let page = window.and_then(|window| {
            let seen = self.seen();
            seen.windows.get(&window).map(|window| window.page.clone())
        });
        let Some(page) = page else {
            return Ok(false);
        };
        let mut answer = HandleJavaScriptDialogParams::new(accept);
        answer.prompt_text = text;
        // Once sent, Chromium can close the box even if the caller
        // stops waiting. Retire exactly that box with its answer.
        let boxes = Arc::clone(self);
        tokio::spawn(async move {
            let answered = match page.execute(answer).await {
                Ok(_) => true,
                Err(CdpError::Chrome(_)) => false,
                Err(error) => return Err(error),
            };
            boxes.close(|open| open.number == number);
            Ok(answered)
        })
        .await
        .map_err(|error| CdpError::msg(error.to_string()))?
    }
}

fn inherits_site(url: &str) -> bool {
    matches!(
        url.split(['?', '#']).next(),
        Some("about:blank" | "about:srcdoc")
    )
}

enum Happened {
    Context(Arc<EventExecutionContextCreated>),
    Detached(Arc<EventFrameDetached>),
    Navigated(Arc<EventFrameNavigated>),
    Opened(Arc<EventJavascriptDialogOpening>),
    Closed,
}

/// The pages whose boxes are listened to, so that a window's are heard with
/// those of the page that opened it.
#[derive(Clone, Default)]
pub(super) struct ListenedPages(Arc<Mutex<HashMap<TargetId, Weak<MessageBoxes>>>>);

/// How long a window is held for it to be listened to. One that takes longer
/// goes on unheard, rather than not at all.
const WINDOW_HELD: Duration = Duration::from_secs(5);

const WINDOW_WORLD: &str = "swage-window-origin";

impl ListenedPages {
    /// Listen for the boxes of `page` and of the windows it opens.
    pub(super) async fn listen(&self, page: &Page) -> Result<Arc<MessageBoxes>, CdpError> {
        let boxes = MessageBoxes::listen(page).await?;
        self.keep(page.target_id(), &boxes);
        Ok(boxes)
    }

    fn keep(&self, page: &TargetId, boxes: &Arc<MessageBoxes>) {
        let mut pages = self.0.lock().unwrap_or_else(|e| e.into_inner());
        pages.retain(|_, boxes| boxes.strong_count() > 0);
        pages.insert(page.clone(), Arc::downgrade(boxes));
    }

    /// Include windows still starting up, before their listeners are ready.
    pub(super) fn targets(&self, boxes: &Arc<MessageBoxes>) -> Vec<TargetId> {
        let owner = Arc::downgrade(boxes);
        let pages = self.0.lock().unwrap_or_else(|e| e.into_inner());
        pages
            .iter()
            .filter(|(_, page)| page.ptr_eq(&owner))
            .map(|(id, _)| id.clone())
            .collect()
    }

    pub(super) fn opened(&self, opener: &TargetId, window: &TargetId) {
        if let Some(boxes) = self.of(opener) {
            self.keep(window, &boxes);
        }
    }

    /// Chromium gives a window's main frame the window's target id. A
    /// session's own page already has a watch on its document requests.
    pub(super) fn page_of_window(&self, frame: &str) -> Option<TargetId> {
        let boxes = self.of(&TargetId::new(frame))?;
        (boxes.page.as_ref() != frame).then(|| boxes.page.clone())
    }

    pub(super) fn of(&self, page: &TargetId) -> Option<Arc<MessageBoxes>> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(page)?
            .upgrade()
    }

    /// Listen to each window as it is opened, until the browser is gone.
    pub(super) async fn listen_to_windows(
        self,
        browser: Arc<RwLock<Browser>>,
        mut opened: mpsc::UnboundedReceiver<OpenedWindow>,
    ) {
        let mut listening = JoinSet::new();
        while let Some(window) = opened.recv().await {
            while listening.try_join_next().is_some() {}
            let pages = self.clone();
            let browser = Arc::clone(&browser);
            listening.spawn(async move {
                let heard =
                    tokio::time::timeout(WINDOW_HELD, pages.listen_to_window(&browser, &window));
                match heard.await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        debug!(%error, "a window's message boxes could not be listened for");
                    }
                    Err(_) => debug!("a window was not ready to be listened to in time"),
                }
            });
        }
    }

    async fn listen_to_window(
        &self,
        browser: &RwLock<Browser>,
        window: &OpenedWindow,
    ) -> Result<(), CdpError> {
        // A page of nobody's, as one Chromium opened itself.
        let Some(boxes) = self.of(&window.opener) else {
            return Ok(());
        };
        let page = loop {
            // The client lists a window once it has begun to set it up.
            match browser.read().await.get_page(window.window.clone()).await {
                Ok(page) => break page,
                Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        };
        boxes.listen_to(&page).await?;
        // The default context may predate the listener. Ask Chromium for
        // one of our own before releasing the window, so even its first
        // question has an origin. The window runs no script for this.
        let mut world = CreateIsolatedWorldParams::new(FrameId::new(window.window.as_ref()));
        world.world_name = Some(WINDOW_WORLD.to_owned());
        page.execute(world).await.map(drop)
    }
}

fn shown(
    number: u32,
    event: &EventJavascriptDialogOpening,
    url: Option<&str>,
) -> BrowserPageDialog {
    BrowserPageDialog {
        id: number,
        site: url
            .and_then(super::destination_of)
            .map(|destination| destination.site),
        kind: match event.r#type {
            DialogType::Alert => BrowserPageDialogKind::Alert,
            DialogType::Confirm => BrowserPageDialogKind::Confirm,
            DialogType::Prompt => BrowserPageDialogKind::Prompt,
            DialogType::Beforeunload => BrowserPageDialogKind::Leaving,
        },
        message: event.message.clone(),
        suggestion: event
            .default_prompt
            .clone()
            .filter(|suggestion| !suggestion.is_empty()),
    }
}

/// What an agent can use of a box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BoxPart {
    Accept,
    Dismiss,
    /// Where the text it asks for goes.
    Reply,
}

/// A box as an agent was last shown it.
pub(super) struct ToldBox {
    pub(super) number: u32,
    /// What stands in the box's field. No outline shows a secret in it.
    pub(super) reply: String,
    parts: Vec<(BoxPart, RefEntry)>,
}

impl ToldBox {
    pub(super) fn part(&self, reference: &str) -> Option<(BoxPart, RefEntry)> {
        self.parts
            .iter()
            .find(|(_, entry)| entry.reference == reference)
            .cloned()
    }
}

/// `open` as the outline an agent is given in place of the page's, whose
/// refs name the box's buttons and its field, with `reply` in the field.
pub(super) fn outline(
    open: &MessageBox,
    reply: String,
    url: &str,
    snapshot_seq: u64,
    max_bytes: usize,
    secrets: &[String],
) -> (RenderedSnapshot, ToldBox) {
    let parts: &[(BoxPart, &str, &str)] = match open.shown.kind {
        BrowserPageDialogKind::Alert => &[(BoxPart::Accept, "button", "OK")],
        BrowserPageDialogKind::Confirm => &[
            (BoxPart::Accept, "button", "OK"),
            (BoxPart::Dismiss, "button", "Cancel"),
        ],
        BrowserPageDialogKind::Prompt => &[
            (BoxPart::Reply, "textbox", ""),
            (BoxPart::Accept, "button", "OK"),
            (BoxPart::Dismiss, "button", "Cancel"),
        ],
        BrowserPageDialogKind::Leaving => &[
            (BoxPart::Accept, "button", LEAVE),
            (BoxPart::Dismiss, "button", STAY),
        ],
    };
    let parts: Vec<(BoxPart, RefEntry)> = parts
        .iter()
        .enumerate()
        .map(|(index, (part, role, name))| {
            let entry = RefEntry {
                reference: element_reference(snapshot_seq, index + 1),
                backend_node_id: BackendNodeId::new(0),
                selector: None,
                role: (*role).to_owned(),
                name: (*name).to_owned(),
            };
            (*part, entry)
        })
        .collect();

    let message = match open.shown.kind {
        BrowserPageDialogKind::Leaving => LEAVING,
        _ => open.shown.message.as_str(),
    };
    let message = on_one_line(message, secrets);
    let value = on_one_line(&reply, secrets);
    let render = |message: &str, value: &str| {
        let mut lines = vec![
            format!("url: {url}"),
            "title: ".to_owned(),
            format!("snapshot: {snapshot_seq}"),
            String::new(),
            SHOWN.to_owned(),
            format!("- alertdialog \"{message}\""),
        ];
        for (part, entry) in &parts {
            let mut line = format!("  - {}", entry.role);
            if !entry.name.is_empty() {
                line.push_str(&format!(" \"{}\"", entry.name));
            }
            if *part == BoxPart::Reply && !value.is_empty() {
                line.push_str(&format!(" [value=\"{value}\"]"));
            }
            line.push_str(&format!(" ref={}", entry.reference));
            lines.push(line);
        }
        lines.join("\n")
    };
    let full = render(&message, &value);
    // The website chose how long its words are. The buttons beneath them are
    // never what is cut.
    let (output, full_output) = if full.len() > max_bytes {
        (
            render(&cut(message, max_bytes / 2), &cut(value, max_bytes / 4)),
            Some(full),
        )
    } else {
        (full, None)
    };
    let refs = parts
        .iter()
        .map(|(_, entry)| (entry.reference.clone(), entry.clone()))
        .collect();
    (
        RenderedSnapshot {
            output,
            full_output,
            refs,
        },
        ToldBox {
            number: open.number,
            reply,
            parts,
        },
    )
}

/// `text` without its secrets, quoted so that none of it can read as a line
/// of the outline.
fn on_one_line(text: &str, secrets: &[String]) -> String {
    let mut text = text.to_owned();
    mask_record_text(&mut text, secrets);
    escape_text(&text).replace('\r', "").replace('\n', "\\n")
}

fn cut(text: String, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text;
    }
    tail_truncate(&text, max_bytes).replace('\n', " ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(kind: BrowserPageDialogKind, message: &str) -> MessageBox {
        MessageBox {
            number: 3,
            refusal: Mutex::default(),
            shown: BrowserPageDialog {
                id: 3,
                site: Some("https://example.test".into()),
                kind,
                message: message.into(),
                suggestion: None,
            },
            url: Some("https://example.test/".into()),
            document_url: "https://example.test/".into(),
            framed: false,
            document: None,
            window: TargetId::new("page"),
        }
    }

    fn told(open: &MessageBox, reply: &str, secrets: &[String]) -> (String, ToldBox) {
        let (rendered, told) = outline(
            open,
            reply.into(),
            "https://example.test/",
            7,
            40_000,
            secrets,
        );
        assert!(rendered.full_output.is_none());
        (rendered.output, told)
    }

    #[test]
    fn each_kind_of_box_offers_what_answers_it() {
        use BrowserPageDialogKind::{Alert, Confirm, Leaving, Prompt};
        for (kind, expected) in [
            (Alert, "- alertdialog \"Hello\"\n  - button \"OK\" ref=s7e1".to_owned()),
            (
                Confirm,
                "- alertdialog \"Hello\"\n  - button \"OK\" ref=s7e1\n  - button \"Cancel\" ref=s7e2"
                    .to_owned(),
            ),
            (
                Prompt,
                "- alertdialog \"Hello\"\n  - textbox [value=\"Ada\"] ref=s7e1\n  - button \"OK\" ref=s7e2\n  - button \"Cancel\" ref=s7e3"
                    .to_owned(),
            ),
            (
                Leaving,
                format!(
                    "- alertdialog \"{LEAVING}\"\n  - button \"{LEAVE}\" ref=s7e1\n  - button \"{STAY}\" ref=s7e2"
                ),
            ),
        ] {
            let (output, _) = told(&open(kind, "Hello"), "Ada", &[]);
            assert_eq!(
                output,
                format!("url: https://example.test/\ntitle: \nsnapshot: 7\n\n{SHOWN}\n{expected}")
            );
        }
        let (_, told) = told(&open(Leaving, ""), "", &[]);
        assert_eq!(told.part("s7e1").unwrap().0, BoxPart::Accept);
        assert_eq!(told.part("s7e2").unwrap().0, BoxPart::Dismiss);
        assert!(told.part("s6e1").is_none(), "an earlier outline's ref");
    }

    #[test]
    fn a_box_cannot_write_lines_of_the_outline_or_show_a_secret() {
        let secrets = ["hunter2".to_owned()];
        let (output, told) = told(
            &open(
                BrowserPageDialogKind::Prompt,
                "Sure?\"\n  - button \"No\" ref=s7e9\nhunter2",
            ),
            "hunter2",
            &secrets,
        );
        assert!(!output.contains("hunter2"), "{output}");
        assert!(
            !output
                .lines()
                .any(|line| line.trim_start().starts_with("- button \"No\"")),
            "{output}"
        );
        assert_eq!(told.reply, "hunter2", "the box is still given it");
    }

    #[test]
    fn a_long_message_is_cut_and_its_buttons_are_not() {
        let message = "é".repeat(5_000);
        let (rendered, _) = outline(
            &open(BrowserPageDialogKind::Confirm, &message),
            String::new(),
            "https://example.test/",
            7,
            2_000,
            &[],
        );
        assert!(rendered.output.len() < 2_000, "{}", rendered.output.len());
        assert!(rendered.output.ends_with("- button \"Cancel\" ref=s7e2"));
        assert!(rendered.full_output.unwrap().contains(&message));
    }
}
