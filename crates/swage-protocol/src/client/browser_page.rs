//! A page of the gateway's browser, as the person uses it from a client.
//!
//! The browser runs beside the gateway with no window, so a client draws the
//! page from two views of it that carry the same content: a picture, for the
//! eye, the pointer and touch, and the page's parts — its headings, text and
//! controls in reading order — for a client to build as controls of its own,
//! which a keyboard, a screen reader or a voice then works like any others.
//!
//! What the person does is sent back as [`BrowserPageInput`]s. Some hold what
//! was typed, a password among them, so an input's `Debug` names what kind it
//! is and nothing else.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;
use uuid::Uuid;

/// Show a page to the person: `POST /api/browser-pages`.
///
/// With `session_id`, the page is the one that conversation's agent uses,
/// and the agent is kept from it until it is handed back. Without one, the
/// page belongs to no conversation and closes when the person is done; the
/// site's sign-in stays in the browser either way.
#[derive(Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct OpenBrowserPageRequest {
    pub session_id: Option<Uuid>,
    /// Where to go when there is no page to show yet: always for a page of
    /// no conversation, and for a conversation whose browser has none open.
    /// A page that is already open is shown as it stands.
    pub address: Option<String>,
}

impl std::fmt::Debug for OpenBrowserPageRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenBrowserPageRequest")
            .field("session_id", &self.session_id)
            .finish_non_exhaustive()
    }
}

/// A page the person has open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct BrowserPageSummary {
    pub id: Uuid,
    /// The conversation whose agent gets the page back.
    pub session_id: Option<Uuid>,
    /// The origin of the page it was on when last looked at, such as
    /// `https://example.org`. Absent before a page of a website has opened.
    pub site: Option<String>,
    /// When the person opened it, ISO 8601.
    pub opened_at: String,
}

/// The pages the person has open, oldest first.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
pub struct BrowserPageListResponse {
    pub pages: Vec<BrowserPageSummary>,
}

/// The query of `GET /api/browser-pages/{id}/view`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct BrowserPageViewQuery {
    /// The `stamp` of the view the client has. The answer waits until the
    /// page looks different, and comes after some seconds in any case.
    pub seen: Option<String>,
}

/// What a page shows.
#[derive(Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct BrowserPageView {
    /// Names this view: two with the same stamp show the same.
    pub stamp: String,
    /// The address of the page shown, or the one that was asked for where that
    /// did not open. Empty where it is not known.
    pub address: String,
    pub title: String,
    /// Names the page or the window shown, for the inputs done on it.
    pub window: String,
    /// Whether this is a window the page opened, over the page itself.
    pub popup: bool,
    /// Private input has ruled out pictures for the agent until this page closes.
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub agent_pictures_withheld: bool,
    /// The page as a picture. Absent while it cannot be drawn, as when it is
    /// waiting on a `dialog`.
    pub picture: Option<BrowserPagePicture>,
    /// The page's content and controls in reading order.
    pub parts: Vec<BrowserPagePart>,
    /// Whether part of the page is in the picture alone: a frame of another
    /// site, whose content cannot be read, or the end of a very long page.
    pub parts_missing: bool,
    /// A message the page is showing, which waits for an answer before
    /// anything else on the page can be used.
    pub dialog: Option<BrowserPageDialog>,
    /// Why the address asked for did not open.
    pub problem: Option<String>,
}

impl std::fmt::Debug for BrowserPageView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserPageView")
            .field("stamp", &self.stamp)
            .finish_non_exhaustive()
    }
}

/// The page as it is drawn, whole: a point at (`x`, `y`) of an input is that
/// far across and down it, measured in `width` by `height`.
#[derive(Clone, Serialize, Deserialize, TS, JsonSchema)]
pub struct BrowserPagePicture {
    /// A JPEG, in base 64.
    pub jpeg_base64: String,
    pub width: u32,
    pub height: u32,
}

/// One part of a page. A `reference` names a control for the inputs that act
/// on it, and holds for as long as the control is on the page.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[ts(optional_fields = nullable)]
pub enum BrowserPagePart {
    Heading {
        level: u8,
        text: String,
    },
    Text {
        text: String,
    },
    /// Text the page marks as news to announce, such as an error.
    Alert {
        text: String,
    },
    Link {
        reference: String,
        text: String,
    },
    Button {
        reference: String,
        text: String,
        disabled: bool,
    },
    /// Something to type in.
    Field {
        reference: String,
        label: String,
        /// The page's own further description of the field.
        hint: Option<String>,
        /// What is in it. Absent for a field that hides what is typed.
        value: Option<String>,
        /// Whether anything is in it, for one that hides what is typed.
        filled: bool,
        /// Whether it hides what is typed.
        secret: bool,
        /// The kind of text it takes, as HTML's input types name it, such as
        /// `email`, `tel` or `text`.
        input_type: String,
        /// What it is for, as HTML's `autocomplete` names it, such as
        /// `username` or `one-time-code`.
        autocomplete: Option<String>,
        /// The keyboard that suits it, as HTML's `inputmode` names it.
        input_mode: Option<String>,
        multiline: bool,
        required: bool,
        disabled: bool,
        /// Whether the page says that what is in it is wrong.
        invalid: bool,
        /// Whether typing on the page goes to it now.
        focused: bool,
        /// Where it comes among the fields it belongs with, for one the page
        /// gives no name, so that they can be told apart.
        place: Option<BrowserPageFieldPlace>,
    },
    /// Something that is on or off.
    Check {
        reference: String,
        label: String,
        checked: bool,
        /// Whether it is one of a group of which one is chosen.
        single: bool,
        disabled: bool,
    },
    /// A list one entry is chosen from.
    Choice {
        reference: String,
        label: String,
        options: Vec<BrowserPageOption>,
        disabled: bool,
    },
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
pub struct BrowserPageOption {
    pub text: String,
    pub chosen: bool,
    pub disabled: bool,
}

/// A field's place in a group, counted from one.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
pub struct BrowserPageFieldPlace {
    pub number: u32,
    pub of: u32,
}

/// A message a page is showing through the browser.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct BrowserPageDialog {
    /// Tells this message from any other of the page's, for the answer to
    /// name it by.
    pub id: u32,
    /// The origin that is asking, such as `https://example.org`: that of the
    /// page, or of a frame in it. Absent where it could not be told.
    pub site: Option<String>,
    pub kind: BrowserPageDialogKind,
    pub message: String,
    /// What the page suggests as the answer, for a `prompt`.
    pub suggestion: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BrowserPageDialogKind {
    /// Says something and waits to be closed.
    Alert,
    /// Asks a question answered yes or no.
    Confirm,
    /// Asks for a line of text.
    Prompt,
    /// The page is being left with something on it unsent.
    Leaving,
}

/// Do things on a page, in order: `POST /api/browser-pages/{id}/input`. The
/// first that cannot be done ends them, and the answer says how far they got.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct BrowserPageInputRequest {
    pub inputs: Vec<BrowserPageInput>,
    /// The `window` of the view these were done on. They reach that one alone:
    /// where it has closed, nothing that was meant for it is done to what is
    /// beneath. Without it they are for whatever is on top as they arrive.
    pub window: Option<String>,
}

/// How far the inputs of a [`BrowserPageInputRequest`] got, so that only what
/// the page did not take is done again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct BrowserPageInputResponse {
    /// How many of them the page took whole, from the first.
    pub done: u32,
    /// Where the one after those is a `text`, how many of its characters the
    /// page has confirmed, counted as Unicode code points. A page that was slow
    /// to answer may have taken more.
    pub typed: u32,
    /// The field the rest of that text goes in, where it was named. A code in
    /// several boxes goes on in the one it had reached.
    pub resume: Option<String>,
    /// Why the rest were not carried out, in words for the person. Absent
    /// where all of them were.
    pub stopped: Option<String>,
}

/// One thing the person does on a page.
#[derive(Clone, PartialEq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[ts(optional_fields = nullable)]
pub enum BrowserPageInput {
    /// The main button of a pointer, or a finger, at a point of the picture.
    Pointer {
        phase: BrowserPointerPhase,
        x: f64,
        y: f64,
    },
    /// Turn a wheel at a point of the picture.
    Scroll {
        x: f64,
        y: f64,
        across: f64,
        down: f64,
    },
    /// Press a key that types nothing, such as `Enter` or `ArrowDown`, or a
    /// combination such as Control with `a`, named as a keyboard event's
    /// `key` is.
    /// After a `text` or a `fill` it is for the field that was typed in, and
    /// is not pressed where the page has moved the cursor out of that.
    Key {
        key: String,
        #[serde(default)]
        #[ts(optional, as = "Option<_>")]
        shift: bool,
        #[serde(default)]
        #[ts(optional, as = "Option<_>")]
        control: bool,
        #[serde(default)]
        #[ts(optional, as = "Option<_>")]
        alt: bool,
        #[serde(default)]
        #[ts(optional, as = "Option<_>")]
        meta: bool,
    },
    /// Type where the page's cursor is, or in the field `into` names, which
    /// is given the cursor first where it has lost it. Typing stops where the
    /// page moves the cursor to anything but the next box of a code. So does
    /// one `text` that follows another where the page moved it in between.
    Text {
        text: String,
        into: Option<String>,
    },
    /// Use a link, a button or a checkbox.
    Press {
        reference: String,
    },
    /// Put `text` in a field in place of what is there.
    Fill {
        reference: String,
        text: String,
    },
    /// Choose the entry at `position`, counted from 0, of a list.
    Choose {
        reference: String,
        position: u32,
    },
    /// Open an address.
    Open {
        address: String,
    },
    Back,
    Reload,
    /// Close the window the page opened, back to the page.
    ClosePopup,
    /// Answer the message named `id`. One that has closed takes no answer, and
    /// neither does the one that came after it.
    AnswerDialog {
        id: u32,
        accept: bool,
        /// The line of text a `prompt` asks for.
        text: Option<String>,
    },
    /// The size of the space the client shows the page in, so that the page
    /// lays itself out to fit.
    Resize {
        width: u32,
        height: u32,
        /// How many of the screen's pixels make one of `width`'s.
        scale: f64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BrowserPointerPhase {
    Down,
    Move,
    Up,
}

impl BrowserPageInput {
    /// What kind of input this is, for a record that must not hold what was
    /// typed.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Pointer { .. } => "pointer",
            Self::Scroll { .. } => "scroll",
            Self::Key { .. } => "key",
            Self::Text { .. } => "text",
            Self::Press { .. } => "press",
            Self::Fill { .. } => "fill",
            Self::Choose { .. } => "choose",
            Self::Open { .. } => "open",
            Self::Back => "back",
            Self::Reload => "reload",
            Self::ClosePopup => "close_popup",
            Self::AnswerDialog { .. } => "answer_dialog",
            Self::Resize { .. } => "resize",
        }
    }
}

impl std::fmt::Debug for BrowserPageInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("BrowserPageInput")
            .field(&self.kind())
            .finish()
    }
}

/// What the agent can see once the person has finished with the page.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, JsonSchema)]
pub struct CloseBrowserPageResponse {
    /// The page was handed back with pictures withheld until it closes.
    pub agent_pictures_withheld: bool,
}

/// The person is done with a page: `POST /api/browser-pages/{id}/close`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, JsonSchema)]
pub struct CloseBrowserPageRequest {
    /// Whether they did what they opened the page for. The conversation's
    /// agent then has the page back as it stands, unless the website is
    /// showing a message or a window of its own, which has to be dealt with
    /// first. Otherwise the page closes and the agent is told that it was not
    /// done.
    pub finished: bool,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn what_was_typed_is_in_no_debug_output() {
        let typed = "correct-horse-battery";
        let request = BrowserPageInputRequest {
            window: None,
            inputs: vec![
                BrowserPageInput::Text {
                    text: typed.into(),
                    into: None,
                },
                BrowserPageInput::Fill {
                    reference: "1-a-2".into(),
                    text: typed.into(),
                },
                BrowserPageInput::Key {
                    key: typed.into(),
                    shift: false,
                    control: false,
                    alt: false,
                    meta: false,
                },
                BrowserPageInput::AnswerDialog {
                    id: 1,
                    accept: true,
                    text: Some(typed.into()),
                },
                BrowserPageInput::Open {
                    address: format!("https://example.org/?token={typed}"),
                },
            ],
        };
        let shown = format!("{request:?}");
        assert!(!shown.contains(typed), "{shown}");
        assert!(shown.contains("fill"), "{shown}");

        let opened = OpenBrowserPageRequest {
            session_id: None,
            address: Some(format!("https://example.org/?token={typed}")),
        };
        assert!(!format!("{opened:?}").contains(typed));
    }

    #[test]
    fn an_input_is_tagged_by_its_kind_on_the_wire() {
        for input in [
            BrowserPageInput::Back,
            BrowserPageInput::Fill {
                reference: "1-a-2".into(),
                text: "hello".into(),
            },
            BrowserPageInput::Scroll {
                x: 1.0,
                y: 2.0,
                across: 0.0,
                down: 120.0,
            },
        ] {
            let wire = serde_json::to_value(&input).unwrap();
            assert_eq!(wire["kind"], input.kind());
            assert_eq!(
                serde_json::from_value::<BrowserPageInput>(wire).unwrap(),
                input
            );
        }
        // A plain key names no modifiers.
        assert_eq!(
            serde_json::from_value::<BrowserPageInput>(json!({"kind": "key", "key": "Enter"}))
                .unwrap(),
            BrowserPageInput::Key {
                key: "Enter".into(),
                shift: false,
                control: false,
                alt: false,
                meta: false,
            }
        );
    }
}
