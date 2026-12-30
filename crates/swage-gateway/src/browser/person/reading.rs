//! A page's content and controls, read for the person who is using it.
//!
//! Each document of the page is read by a script in a world of Swage's own,
//! where the page's scripts cannot see it or stand in for what it calls. A
//! control's reference names that world, so a later input finds the control
//! again, and finds nothing once its document has gone.

use std::time::Duration;

use chromiumoxide::Page;
use chromiumoxide::cdp::browser_protocol::dom::{BackendNodeId, ResolveNodeParams};
use chromiumoxide::cdp::browser_protocol::page::{
    CreateIsolatedWorldParams, FrameId, FrameTree, GetFrameTreeParams,
};
use chromiumoxide::cdp::js_protocol::runtime::{
    CallFunctionOnParams, EvaluateParams, ExecutionContextId,
};
use chromiumoxide::error::CdpError;
use serde::Deserialize;
use serde_json::{Value, json};
use swage_protocol::client::browser_page::BrowserPagePart;
use tokio::time::{Instant, timeout_at};
use tracing::debug;

const KNOWN_CONTROLS: &str = include_str!("known_controls.js");
const READ_PARTS: &str = include_str!("read_parts.js");
const USE_PART: &str = include_str!("use_part.js");
const CURSOR_FIELD: &str = include_str!("cursor_field.js");
const FIELD_KIND: &str = include_str!("field_kind.js");
const CODE_BOXES: &str = include_str!("code_boxes.js");
const WORLD: &str = "swage";

/// The most parts of a page one view carries. A page with more is told as
/// having some in its picture alone.
const MOST_PARTS: usize = 600;

/// What a page says and offers, over all its documents that can be read.
#[derive(Default)]
pub(super) struct Reading {
    pub(super) title: String,
    pub(super) parts: Vec<BrowserPagePart>,
    pub(super) parts_missing: bool,
}

#[derive(Deserialize)]
struct DocumentReading {
    title: String,
    parts: Vec<BrowserPagePart>,
    /// Whether the document holds something that was left out.
    missing: bool,
    /// How many frames it shows.
    frames: usize,
    /// Whether the document itself is large enough to see.
    shown: bool,
}

/// Read `page`: its own document, then those of the frames in it. A frame
/// whose site Chromium keeps in a process of its own is not among them.
pub(super) async fn read(page: &Page, budget: Duration) -> Result<Reading, CdpError> {
    let until = Instant::now() + budget;
    let tree = page
        .execute(GetFrameTreeParams::default())
        .await?
        .result
        .frame_tree;
    let main = read_document(page, &tree.frame.id, MOST_PARTS).await?;
    Ok(
        including_frames(main, frames_inside(&tree), until, |frame, room| {
            read_document(page, frame, room)
        })
        .await,
    )
}

/// Each frame gets what remains of one deadline. Keep every document
/// already read if another site is still loading when time runs out.
async fn including_frames<'a, F>(
    main: DocumentReading,
    frames: Vec<&'a FrameId>,
    until: Instant,
    mut read: impl FnMut(&'a FrameId, usize) -> F,
) -> Reading
where
    F: Future<Output = Result<DocumentReading, CdpError>>,
{
    let mut reading = Reading {
        title: main.title,
        parts: main.parts,
        parts_missing: main.missing,
    };
    let mut frames_shown = main.frames;
    let mut frames_read = 0;
    for frame in frames {
        let room = MOST_PARTS.saturating_sub(reading.parts.len());
        if room == 0 || Instant::now() >= until {
            break;
        }
        let inside = match timeout_at(until, read(frame, room)).await {
            Ok(Ok(inside)) => inside,
            // A frame can go while the page is being read.
            Ok(Err(_)) => continue,
            Err(_) => break,
        };
        if !inside.shown {
            continue;
        }
        frames_read += 1;
        frames_shown += inside.frames;
        reading.parts.extend(inside.parts);
        reading.parts_missing |= inside.missing;
    }
    reading.parts_missing |= frames_shown > frames_read;
    reading
}

fn frames_inside(tree: &FrameTree) -> Vec<&FrameId> {
    let mut frames = Vec::new();
    for child in tree.child_frames.iter().flatten() {
        frames.push(&child.frame.id);
        frames.extend(frames_inside(child));
    }
    frames
}

async fn read_document(
    page: &Page,
    frame: &FrameId,
    room: usize,
) -> Result<DocumentReading, CdpError> {
    let context = world_in(page, frame).await?;
    let read = format!(
        "({READ_PARTS})({}, {room}, {FIELD_KIND}, {CODE_BOXES})",
        controls_of(context)
    );
    let read = run(page, context, read, false).await?;
    Ok(serde_json::from_value(read)?)
}

/// What the world `context` keeps about its document's controls, as a script.
fn controls_of(context: ExecutionContextId) -> String {
    format!("({KNOWN_CONTROLS})({})", context.inner())
}

async fn world_in(page: &Page, frame: &FrameId) -> Result<ExecutionContextId, CdpError> {
    let mut world = CreateIsolatedWorldParams::new(frame.clone());
    // Chromium answers with the world it already made under this name, for
    // as long as the document lasts.
    world.world_name = Some(WORLD.to_owned());
    Ok(page.execute(world).await?.result.execution_context_id)
}

/// Whether what is typed in a field is kept from the agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FieldKind {
    /// An ordinary field, which the agent reads as it reads the page.
    Open,
    /// One for a password or a code, or whose kind cannot be told.
    Kept,
}

impl FieldKind {
    /// The kind as `field_kind.js` names it.
    pub(super) fn told(answer: Option<&Value>) -> Self {
        match answer.and_then(Value::as_str) {
            Some("open") => Self::Open,
            _ => Self::Kept,
        }
    }
}

/// The field that has the page's cursor.
pub(super) struct CursorField {
    pub(super) kind: FieldKind,
    /// The field, and those after it that one code goes on in. For one in a
    /// document no script can enter it is the frame that is known. Empty where
    /// the cursor is in no field.
    pub(super) parts: Vec<FieldPart>,
    /// What it holds, for one that is kept from the agent and tells.
    pub(super) kept: Option<String>,
    /// What of that is before the selection and after it, so on either side
    /// of what is typed next.
    pub(super) around: Option<(String, String)>,
    /// The most characters it takes, for one that is kept and has a limit.
    pub(super) limit: Option<usize>,
    /// Whether it is in a frame of the page, whether or not that can be read.
    pub(super) framed: bool,
    /// The fields a code is spread over, where this is one of them.
    pub(super) boxes: Option<Boxes>,
}

/// A field that typing goes to or goes on in.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(super) struct FieldPart {
    pub(super) reference: String,
    /// How many more characters it takes, where that is known.
    pub(super) room: Option<usize>,
}

/// Fields that each hold one character of a code, in the page's order.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(super) struct Boxes {
    pub(super) values: Vec<String>,
    /// The one that has the cursor.
    pub(super) at: usize,
}

impl Boxes {
    /// What they hold once `text` is typed on from the cursor: the page moves
    /// it along from one to the next.
    pub(super) fn with(mut self, text: &str) -> Self {
        for character in text.trim().chars() {
            let Some(value) = self.values.get_mut(self.at) else {
                break;
            };
            *value = character.to_string();
            self.at += 1;
        }
        self
    }

    /// The code as they hold it together.
    pub(super) fn together(&self) -> String {
        self.values.iter().map(|value| value.trim()).collect()
    }

    pub(super) fn full(&self) -> bool {
        self.values.iter().all(|value| !value.trim().is_empty())
    }
}

impl CursorField {
    /// One in a document a script cannot enter, such as a frame of another
    /// site.
    pub(super) const UNTOLD: Self = Self {
        kind: FieldKind::Kept,
        parts: Vec::new(),
        kept: None,
        around: None,
        limit: None,
        framed: true,
        boxes: None,
    };
}

pub(super) async fn cursor_field(page: &Page) -> Result<CursorField, CdpError> {
    let tree = page
        .execute(GetFrameTreeParams::default())
        .await?
        .result
        .frame_tree;
    let documents = std::iter::once((&tree.frame.id, false))
        .chain(frames_inside(&tree).into_iter().map(|frame| (frame, true)));
    let mut untold = CursorField::UNTOLD;
    for (frame, framed) in documents {
        // A frame can go while the page is being read.
        let Ok(context) = world_in(page, frame).await else {
            continue;
        };
        let asked = format!(
            "({CURSOR_FIELD})({}, {FIELD_KIND}, {CODE_BOXES})",
            controls_of(context)
        );
        let mut field = run(page, context, asked, false).await?;
        let parts = serde_json::from_value(field["parts"].take()).unwrap_or_default();
        match field["kind"].as_str() {
            Some("elsewhere") => {}
            // The innermost frame that can be told of, unless what is in it
            // can be read.
            Some("frame") => untold.parts = parts,
            _ => {
                return Ok(CursorField {
                    kind: FieldKind::told(field.get("kind")),
                    parts,
                    around: serde_json::from_value(field["around"].take()).unwrap_or_default(),
                    kept: field["value"].as_str().map(str::to_owned),
                    limit: limit_told(&field),
                    framed,
                    boxes: serde_json::from_value(field["boxes"].take()).unwrap_or_default(),
                });
            }
        }
    }
    Ok(untold)
}

fn limit_told(field: &Value) -> Option<usize> {
    field["limit"]
        .as_u64()
        .and_then(|limit| usize::try_from(limit).ok())
}

/// A field of the page's own document, asked its kind.
pub(super) struct FieldTold {
    pub(super) kind: FieldKind,
    /// The most characters it takes, where it sets a limit.
    pub(super) limit: Option<usize>,
    /// What the boxes of a code hold together, where it is one of them.
    pub(super) code: Option<String>,
}

/// Ask `field`, of the page's own document, for its kind in Swage's world of
/// that document: the page's scripts neither see it asked nor can answer, and
/// the fields that world knows to be kept are kept whatever they say now. One
/// that does not answer is kept.
pub(super) async fn field_told(page: &Page, main: &FrameId, field: BackendNodeId) -> FieldTold {
    let asked = async {
        let world = world_in(page, main).await?;
        let object = page
            .execute(
                ResolveNodeParams::builder()
                    .backend_node_id(field)
                    .execution_context_id(world)
                    .build(),
            )
            .await?
            .result
            .object
            .object_id
            .ok_or_else(|| CdpError::msg("the field is no longer on the page"))?;
        let ask = CallFunctionOnParams::builder()
            .function_declaration(format!(
                "function () {{ return {{ kind: ({FIELD_KIND})(this), \
                 limit: this.maxLength > 0 ? this.maxLength : null, \
                 code: ({CODE_BOXES})(this, {FIELD_KIND})?.group.map((box) => box.value).join(\"\") }}; }}"
            ))
            .object_id(object)
            .return_by_value(true)
            .build()
            .map_err(CdpError::msg)?;
        page.execute(ask).await
    };
    let told = match asked.await {
        Ok(answer) => answer.result.result.value.clone().unwrap_or_default(),
        Err(error) => {
            debug!(%error, "a filled field did not tell its kind");
            Value::Null
        }
    };
    FieldTold {
        kind: FieldKind::told(told.get("kind")),
        limit: limit_told(&told),
        code: told["code"].as_str().map(str::to_owned),
    }
}

async fn run(
    page: &Page,
    context: ExecutionContextId,
    script: String,
    by_person: bool,
) -> Result<Value, CdpError> {
    let script = EvaluateParams::builder()
        .expression(script)
        .context_id(context)
        .return_by_value(true)
        .user_gesture(by_person)
        .build()
        .map_err(CdpError::msg)?;
    let ran = page.execute(script).await?.result;
    if let Some(exception) = ran.exception_details {
        return Err(CdpError::msg(exception.text));
    }
    Ok(ran.result.value.unwrap_or_default())
}

/// What to do with a control.
#[derive(Clone, Copy)]
pub(super) enum Act<'a> {
    /// Bring it into view and give it the cursor, to be used next.
    Ready,
    Press,
    Fill(&'a str),
    Choose(u32),
    /// Tell whether the cursor is in it, and do nothing to it: [`Next::Type`]
    /// where it is.
    Ask,
    /// Tell the same, and where it is have typing replace what the field
    /// holds.
    AskToReplace,
    /// Give it the cursor, as it stands.
    Enter,
}

/// What is left to do once the page has taken an [`Act`].
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Next {
    /// Nothing.
    Done,
    /// Use the control, whose value is set in one go where `whole`.
    Use { whole: bool },
    /// Type in the field, over what is selected there.
    Type,
    /// Press the key named, which uses the control as from a keyboard.
    Key(&'static str),
    /// The cursor is somewhere else.
    Elsewhere,
    /// The control is no longer on the page.
    Gone,
    /// Answer the message that the page showed before the control had
    /// answered.
    Message,
}

/// Act on the control `reference` names. An error is one of the control's
/// document having gone, as after a move to another page.
pub(super) async fn act(page: &Page, reference: &str, act: Act<'_>) -> Result<Next, CdpError> {
    let Some(control) = Reference::parse(reference) else {
        return Ok(Next::Gone);
    };
    let (name, value) = match act {
        Act::Ready => ("ready", Value::Null),
        Act::Press => ("press", Value::Null),
        Act::Fill(text) => ("fill", json!(text)),
        Act::Choose(position) => ("choose", json!(position)),
        Act::Ask => ("ask", Value::Null),
        Act::AskToReplace => ("ask to replace", Value::Null),
        Act::Enter => ("enter", Value::Null),
    };
    let script = format!(
        "({USE_PART})({}, {}, {}, {value})",
        json!(control.mark),
        control.number,
        json!(name),
    );
    let answer = run(page, ExecutionContextId::new(control.context), script, true).await?;
    Ok(match answer.as_str() {
        Some("done") => Next::Done,
        Some("ready") => Next::Use { whole: false },
        Some("ready whole") => Next::Use { whole: true },
        Some("type") => Next::Type,
        Some("elsewhere") => Next::Elsewhere,
        Some("Enter") => Next::Key("Enter"),
        Some(" ") => Next::Key(" "),
        _ => Next::Gone,
    })
}

/// The name `read_parts.js` gives a control: the world it was read in, the
/// mark of that world, since Chromium numbers worlds afresh in each of its
/// processes, and the control's number there.
struct Reference<'a> {
    context: i64,
    mark: &'a str,
    number: u64,
}

impl<'a> Reference<'a> {
    fn parse(reference: &'a str) -> Option<Self> {
        let mut pieces = reference.splitn(3, '-');
        Some(Self {
            context: pieces.next()?.parse().ok()?,
            mark: pieces.next()?,
            number: pieces.next()?.parse().ok()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_loading_frame_leaves_the_main_controls_available() {
        let main: DocumentReading = serde_json::from_value(json!({
            "title": "Shop", "missing": false, "frames": 1, "shown": true,
            "parts": [{"kind": "button", "reference": "1-a-4", "text": "Checkout"}]
        }))
        .unwrap();
        let frame = FrameId::new("advert");
        let until = Instant::now() + Duration::from_millis(10);
        let reading = including_frames(main, vec![&frame], until, |_, _| std::future::pending());
        let reading = tokio::time::timeout(Duration::from_secs(1), reading)
            .await
            .expect("the view does not wait for the advert");
        assert!(reading.parts_missing);
        assert_eq!(reading.parts.len(), 1);
        assert_eq!(json!(reading.parts)[0]["text"], "Checkout");
    }

    #[test]
    fn a_reference_names_the_world_and_the_control() {
        let reference = Reference::parse("7-00ff-12").unwrap();
        assert_eq!(
            (reference.context, reference.mark, reference.number),
            (7, "00ff", 12)
        );
        for broken in ["", "7", "7-00ff", "7-00ff-", "seven-00ff-12", "7-00ff-1-2"] {
            assert!(Reference::parse(broken).is_none(), "{broken}");
        }
    }

    #[test]
    fn a_code_is_typed_on_from_the_box_with_the_cursor() {
        let boxes = |values: &[&str], at| Boxes {
            values: values.iter().map(|value| (*value).to_owned()).collect(),
            at,
        };
        let one = boxes(&["4", "9", "", "8"], 2).with("3");
        assert_eq!((one.together().as_str(), one.full()), ("4938", true));
        let part = boxes(&["", "", "", ""], 0).with("49");
        assert_eq!((part.together().as_str(), part.full()), ("49", false));
        // There is no box for the last.
        assert_eq!(boxes(&["1", "2"], 1).with("34").together(), "13");
    }

    /// The parts as the script names them are the ones the wire carries.
    #[test]
    fn a_document_reads_as_the_parts_a_client_is_sent() {
        let read: DocumentReading = serde_json::from_value(json!({
            "title": "Sign in",
            "missing": false,
            "frames": 0,
            "shown": true,
            "parts": [
                {"kind": "heading", "level": 1, "text": "Sign in"},
                {"kind": "field", "reference": "1-a-1", "label": "Password", "hint": null,
                 "value": null, "filled": true, "secret": true, "input_type": "password",
                 "autocomplete": "current-password", "input_mode": null, "multiline": false,
                 "required": true, "disabled": false, "invalid": false, "focused": false,
                 "place": null},
                {"kind": "check", "reference": "1-a-2", "label": "Keep me signed in",
                 "checked": false, "single": false, "disabled": false},
                {"kind": "choice", "reference": "1-a-3", "label": "Country", "disabled": false,
                 "options": [{"text": "Japan", "chosen": true, "disabled": false}]},
                {"kind": "button", "reference": "1-a-4", "text": "Next", "disabled": false},
                {"kind": "link", "reference": "1-a-5", "text": "Forgotten it?"},
                {"kind": "alert", "text": "That was not right"},
                {"kind": "text", "text": "Welcome back"}
            ]
        }))
        .unwrap();
        assert_eq!(read.parts.len(), 8);
    }
}
