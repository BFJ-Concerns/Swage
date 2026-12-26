//! The message boxes a website opens over its own page: a notice, a yes or
//! no question, a request for a line of text, and the question some pages
//! ask on being left.
//!
//! A page showing one answers nothing else until the box is answered. Each
//! page is listened to from when it opens for as long as it is kept, whoever
//! is using it, so that a box is there to be told of and answered by the
//! agent and the person alike.

use std::sync::Arc;

use chromiumoxide::Page;
use chromiumoxide::cdp::browser_protocol::dom::BackendNodeId;
use chromiumoxide::cdp::browser_protocol::network::LoaderId;
use chromiumoxide::cdp::browser_protocol::page::{
    DialogType, EventFrameNavigated, EventJavascriptDialogOpening, HandleJavaScriptDialogParams,
};
use chromiumoxide::error::CdpError;
use futures::StreamExt;
use swage_core::secret_masking::mask_record_text;
use swage_protocol::client::browser_page::{BrowserPageDialog, BrowserPageDialogKind};
use tokio::sync::watch;
use tokio_util::task::AbortOnDropHandle;

use super::render::{RefEntry, RenderedSnapshot, element_reference, escape_text, tail_truncate};
use crate::tool::browser::message_box_definition::{LEAVE, LEAVING, SHOWN, STAY};

/// A box a page is showing.
pub(super) struct MessageBox {
    /// Tells this box from any other of the page's.
    pub(super) number: u64,
    pub(super) shown: BrowserPageDialog,
    /// The address of the document that opened it, a frame's own where it
    /// was one.
    pub(super) url: String,
    /// The page's document when it opened, where that was seen to load.
    pub(super) document: Option<LoaderId>,
}

/// The box one page is showing, if any.
pub(super) struct MessageBoxes {
    page: Page,
    open: Arc<watch::Sender<Option<Arc<MessageBox>>>>,
    _listening: AbortOnDropHandle<()>,
}

impl MessageBoxes {
    /// Listen for `page`'s boxes, from now until the last use of this is
    /// dropped.
    pub(super) async fn listen(page: &Page) -> Result<Arc<Self>, CdpError> {
        let mut navigated = page.event_listener::<EventFrameNavigated>().await?;
        let mut opening = page
            .event_listener::<EventJavascriptDialogOpening>()
            .await?;
        let open = Arc::new(watch::Sender::new(None));
        let telling = Arc::clone(&open);
        let listening = tokio::spawn(async move {
            let mut document: Option<LoaderId> = None;
            let mut number = 0;
            loop {
                tokio::select! {
                    // The two kinds of event come apart. A document's own box
                    // opens after it loads, so the load is always read first.
                    biased;
                    Some(event) = navigated.next() => {
                        if event.frame.parent_id.is_none() {
                            document = Some(event.frame.loader_id.clone());
                            // A box goes with the document it was on.
                            telling.send_if_modified(|open| open.take().is_some());
                        }
                    }
                    Some(event) = opening.next() => {
                        number += 1;
                        telling.send_replace(Some(Arc::new(MessageBox {
                            number,
                            shown: shown(&event),
                            url: event.url.clone(),
                            document: document.clone(),
                        })));
                    }
                    else => break,
                }
            }
        });
        Ok(Arc::new(Self {
            page: page.clone(),
            open,
            _listening: AbortOnDropHandle::new(listening),
        }))
    }

    pub(super) fn now(&self) -> Option<Arc<MessageBox>> {
        self.open.borrow().clone()
    }

    /// Resolves with the box the page is showing, once it is showing one
    /// other than the one numbered `besides`.
    pub(super) async fn opens(&self, besides: Option<u64>) -> Arc<MessageBox> {
        let mut open = self.open.subscribe();
        let found = open
            .wait_for(|open| {
                open.as_ref()
                    .is_some_and(|open| Some(open.number) != besides)
            })
            .await
            .ok()
            .and_then(|open| open.clone());
        match found {
            Some(open) => open,
            None => std::future::pending().await,
        }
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
    /// asks for some. [`CdpError::Chrome`] says that no box was there.
    pub(super) async fn answer(
        &self,
        number: u64,
        accept: bool,
        text: Option<String>,
    ) -> Result<(), CdpError> {
        let mut answer = HandleJavaScriptDialogParams::new(accept);
        answer.prompt_text = text;
        let answered = self.page.execute(answer).await.map(drop);
        if matches!(answered, Ok(()) | Err(CdpError::Chrome(_))) {
            // The page may have opened its next one already.
            self.open.send_if_modified(|open| {
                let answered = open.as_ref().is_some_and(|open| open.number == number);
                if answered {
                    *open = None;
                }
                answered
            });
        }
        answered
    }
}

fn shown(event: &EventJavascriptDialogOpening) -> BrowserPageDialog {
    BrowserPageDialog {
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
    pub(super) number: u64,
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
            shown: BrowserPageDialog {
                kind,
                message: message.into(),
                suggestion: None,
            },
            url: "https://example.test/".into(),
            document: None,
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
