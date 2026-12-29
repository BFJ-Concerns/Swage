//! Keys as Chromium takes them, and what the person has typed with them.

use chromiumoxide::cdp::browser_protocol::input::{
    DispatchKeyEventParams, DispatchKeyEventType, InsertTextParams,
};
use chromiumoxide::error::CdpError;
use chromiumoxide::keys::{KeyDefinition, get_key_definition};
use chromiumoxide::{Command, Page};

use super::reading::{Boxes, CursorField, FieldKind, FieldTold};

/// The keys held down with another, as Chromium's input commands count them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Modifiers(i64);

impl Modifiers {
    pub(super) fn new(shift: bool, control: bool, alt: bool, meta: bool) -> Self {
        Self(
            i64::from(alt)
                | (i64::from(control) << 1)
                | (i64::from(meta) << 2)
                | (i64::from(shift) << 3),
        )
    }

    /// Whether the keys make a command of the one they are held with, so
    /// that it types nothing.
    pub(super) fn command(self) -> bool {
        self.0 & 0b0111 != 0
    }
}

/// The key a keyboard event names, or `None` for one this keyboard has not.
pub(super) fn key(name: &str) -> Option<&'static KeyDefinition> {
    get_key_definition(name)
}

/// Longer text than this goes to the page in one piece, as a paste does.
const TYPED_CHARACTERS: usize = 200;

/// A part of a text that goes to the page by itself. Each character is a key
/// press of its own, which a page of separate boxes for the digits of a code
/// moves along by; one no key gives, and long text, is put in as an input
/// method puts it.
#[derive(Debug, Clone)]
pub(super) enum Stroke {
    Key(&'static KeyDefinition),
    Inserted(String),
}

impl Stroke {
    pub(super) fn all_of(text: &str) -> Vec<Self> {
        if text.contains(['\n', '\r']) || text.chars().count() > TYPED_CHARACTERS {
            return vec![Self::Inserted(text.to_owned())];
        }
        text.chars()
            .map(|character| {
                let character = character.to_string();
                key(&character).map_or(Self::Inserted(character), Self::Key)
            })
            .collect()
    }

    /// The text it types.
    pub(super) fn text(&self) -> &str {
        match self {
            Self::Key(key) => key.text.unwrap_or(key.key),
            Self::Inserted(text) => text,
        }
    }

    pub(super) async fn send(self, page: &Page) -> Result<(), CdpError> {
        match self {
            Self::Key(key) => press(page, key, Modifiers::default()).await,
            Self::Inserted(text) => send(page, InsertTextParams::new(text)).await,
        }
    }
}

pub(super) async fn press(
    page: &Page,
    key: &KeyDefinition,
    modifiers: Modifiers,
) -> Result<(), CdpError> {
    let (down, up) = strokes(key, modifiers);
    send(page, down).await?;
    send(page, up).await
}

async fn send(page: &Page, command: impl Command) -> Result<(), CdpError> {
    page.execute(command).await.map(drop)
}

/// Pressing a key and letting it go.
fn strokes(
    key: &KeyDefinition,
    modifiers: Modifiers,
) -> (DispatchKeyEventParams, DispatchKeyEventParams) {
    let text = key
        .text
        .or_else(|| (key.key.chars().count() == 1).then_some(key.key))
        .filter(|_| !modifiers.command());
    let stroke = |kind| {
        let mut stroke = DispatchKeyEventParams::new(kind);
        stroke.key = Some(key.key.to_owned());
        stroke.code = Some(key.code.to_owned());
        stroke.windows_virtual_key_code = Some(key.key_code);
        stroke.native_virtual_key_code = Some(key.key_code);
        stroke.modifiers = Some(modifiers.0);
        stroke
    };
    let mut down = stroke(if text.is_some() {
        DispatchKeyEventType::KeyDown
    } else {
        DispatchKeyEventType::RawKeyDown
    });
    down.text = text.map(str::to_owned);
    (down, stroke(DispatchKeyEventType::KeyUp))
}

/// The passwords and codes the person has typed on a page: each run of keys
/// that went into one field, and what such a field held each time they left
/// off typing in it, which corrections make something else than any run. Where
/// the page shows one again as it was typed, the agent is not given it.
#[derive(Default)]
pub(super) struct Typed {
    run: String,
    /// The field the run went into last, and those one code goes on in after
    /// it, as far as they are known.
    run_in: Vec<String>,
    runs: Vec<String>,
    /// What the field the run went into holds with it, where that is more
    /// than the run.
    whole: Option<Whole>,
    /// Whether the field with the cursor has changed since it was last read.
    changed: bool,
    anything: bool,
    /// What the boxes of a code held together when last seen or typed in, with
    /// whether each held something.
    boxed: Option<(String, bool)>,
    /// The short runs typed one after the other in fields that do not tell of
    /// each other. They may be the characters of one code.
    pieces: Vec<String>,
    /// Whether some of it could be in a picture of the page with nothing to
    /// tell that it is: it is too short to look for, or a frame has it.
    unseen: bool,
}

/// A field that was typed in with something in it already. The page may go on
/// as it takes the last character, with no time to read the field again.
struct Whole {
    reference: String,
    before: String,
    typed: String,
    after: String,
}

/// Runs shorter than this are too common in a page's own words to look for
/// there. The fields they were typed in are still kept from the agent, and
/// no picture is taken of the page.
const SHORTEST_SOUGHT: usize = 4;

impl Typed {
    pub(super) fn continuing(pictures_withheld: bool) -> Self {
        Self {
            unseen: pictures_withheld,
            ..Self::default()
        }
    }

    pub(super) fn pictures_withheld(&self) -> bool {
        self.unseen
    }

    /// `text` was typed in `field`.
    pub(super) fn add(&mut self, text: &str, field: &CursorField) {
        if field.kind == FieldKind::Open {
            self.end_run();
            self.end_code();
            return;
        }
        // The page may have moved the cursor on since the last of the run.
        if self.is_for_another(field) {
            self.end_run();
        }
        self.run_in = field
            .parts
            .iter()
            .map(|part| part.reference.clone())
            .collect();
        let field_known = field.parts.first().map(|part| &part.reference);
        self.leave_whole_unless(field_known);
        self.whole = field
            .around
            .clone()
            .zip(field_known)
            .map(|((before, after), reference)| Whole {
                reference: reference.clone(),
                before,
                typed: text.to_owned(),
                after,
            });
        match &field.boxes {
            Some(boxes) => self.over_boxes(&boxes.clone().with(text)),
            None => self.end_boxes(),
        }
        self.anything |= !text.is_empty();
        // A box for each digit of a code shows the digit by itself.
        self.unseen |= field.framed
            || field.boxes.is_some()
            || field.limit.is_some_and(|limit| limit < SHORTEST_SOUGHT);
        self.changed = true;
        self.run.push_str(text);
    }

    /// Whether `field` is known to be neither the one the run went into nor
    /// another part of the same code, before it or after it.
    fn is_for_another(&self, field: &CursorField) -> bool {
        let (Some(last), Some(now)) = (self.run_in.first(), field.parts.first()) else {
            return false;
        };
        !self.run_in.contains(&now.reference)
            && field.parts.iter().all(|part| part.reference != *last)
    }

    /// A character was taken back.
    pub(super) fn rub_out(&mut self) {
        self.run.pop();
        if let Some(whole) = &mut self.whole
            && whole.typed.pop().is_none()
        {
            whole.before.pop();
        }
        self.changed = true;
    }

    /// A key that moves about in a field may have changed it too.
    pub(super) fn may_have_changed(&mut self) {
        self.changed = true;
    }

    /// Whether the field with the cursor is to be read, now that the person
    /// leaves off typing in it.
    pub(super) fn take_changed(&mut self) -> bool {
        std::mem::take(&mut self.changed)
    }

    /// The field typed in, one for a password or a code, is `field` as the
    /// person leaves off typing in it.
    pub(super) fn held(&mut self, field: &CursorField) {
        if let Some(boxes) = &field.boxes {
            self.over_boxes(boxes);
        }
        let Some(value) = &field.kept else {
            return;
        };
        // It tells for itself what it holds, and for no other.
        self.leave_whole_unless(field.parts.first().map(|part| &part.reference));
        self.whole = None;
        self.anything |= !value.is_empty();
        let length = value.trim().chars().count();
        if length > 0 && field.boxes.is_some() {
            // The boxes are looked for together.
            if self.run.trim().chars().count() < SHORTEST_SOUGHT {
                self.run.clear();
            }
            return;
        }
        if length == 1 && self.run.trim().chars().count() <= 1 {
            self.run = value.trim().to_owned();
            return;
        }
        if length > 0 {
            // The run may be no more than what put the value right.
            let run = std::mem::take(&mut self.run);
            self.keep(&run);
        }
        self.keep_and_judge(value);
    }

    /// Keep what the field typed in last holds, unless it is `field`.
    fn leave_whole_unless(&mut self, field: Option<&String>) {
        if let Some(whole) = self.whole.take_if(|whole| Some(&whole.reference) != field) {
            self.keep(&format!("{}{}{}", whole.before, whole.typed, whole.after));
        }
    }

    /// What is typed next goes somewhere else.
    pub(super) fn end_run(&mut self) {
        self.leave_whole_unless(None);
        self.run_in.clear();
        let run = std::mem::take(&mut self.run);
        let piece = run.trim();
        let length = piece.chars().count();
        // The boxes of a code are looked for together.
        if self.boxed.is_some() && length < SHORTEST_SOUGHT {
            return;
        }
        if (1..SHORTEST_SOUGHT).contains(&length) {
            self.pieces.push(piece.to_owned());
        } else if !piece.is_empty() {
            self.end_pieces();
        }
        self.keep_and_judge(&run);
    }

    /// The boxes of a code hold `boxes`. A page repeats the code whole, so
    /// that is what is looked for there, whatever order it was typed in.
    fn over_boxes(&mut self, boxes: &Boxes) {
        // One that was whole was a code, though another is begun over it.
        if matches!(self.boxed, Some((_, true))) {
            self.end_boxes();
        }
        self.boxed = Some((boxes.together(), boxes.full()));
    }

    fn end_boxes(&mut self) {
        if let Some((code, _)) = self.boxed.take() {
            self.keep(&code);
        }
    }

    fn end_pieces(&mut self) {
        let pieces = std::mem::take(&mut self.pieces);
        let code = pieces.concat();
        if code.chars().count() >= SHORTEST_SOUGHT {
            self.keep(&code);
            // Nothing tells that the fields belong together, so each of them
            // is known by its own character if the page shows it again.
            self.runs
                .extend(pieces.into_iter().filter(|piece| is_one_character(piece)));
        }
    }

    /// What is typed next is no more of the code typed last.
    fn end_code(&mut self) {
        self.end_boxes();
        self.end_pieces();
    }

    fn keep_and_judge(&mut self, value: &str) {
        self.unseen |= (1..SHORTEST_SOUGHT).contains(&value.trim().chars().count());
        self.keep(value);
    }

    /// One character by itself is as likely a number of the page's own.
    fn keep(&mut self, run: &str) {
        let run = run.trim();
        if !run.is_empty() && !is_one_character(run) && !self.runs.iter().any(|kept| kept == run) {
            self.runs.push(run.to_owned());
        }
    }

    pub(super) fn anything(&self) -> bool {
        self.anything
    }

    /// All of it, now that the person is done with the page.
    pub(super) fn finish(mut self) -> Hidden {
        self.end_run();
        self.end_code();
        Hidden {
            values: self.runs,
            unseen: self.unseen,
        }
    }
}

fn is_one_character(text: &str) -> bool {
    text.chars().count() == 1
}

/// The passwords and codes typed on a page that was handed back.
pub(super) struct Hidden {
    values: Vec<String>,
    /// Whether no picture of the page can be known to be free of them.
    pub(super) unseen: bool,
}

impl Hidden {
    /// The values long enough to be looked for in a page's words.
    pub(super) fn sought(&self) -> impl Iterator<Item = &String> {
        self.values
            .iter()
            .filter(|value| value.chars().count() >= SHORTEST_SOUGHT)
    }

    /// A field that is kept holds `value`, which may be part of a code the
    /// page spread over several.
    pub(super) fn found_in_field(&mut self, value: &str, field: &FieldTold) {
        let value = value.trim();
        let length = value.chars().count();
        if (1..SHORTEST_SOUGHT).contains(&length)
            && (holds_one_of(&self.values, value, field)
                || length > 1 && self.values.iter().any(|typed| typed.contains(value)))
        {
            self.unseen = true;
            if length > 1 {
                self.values.push(value.to_owned());
            }
        }
    }

    pub(super) fn into_values(self) -> Vec<String> {
        self.values
    }
}

/// Whether `field`, which holds `value`, holds one of `values`, or a character
/// of one in a box of its own. A number that shares a digit with a code is not
/// such a box.
pub(super) fn holds_one_of(values: &[String], value: &str, field: &FieldTold) -> bool {
    let value = value.trim();
    !value.is_empty()
        && values.iter().any(|hidden| {
            hidden == value
                || field.limit == Some(1) && hidden.contains(value)
                || field
                    .code
                    .as_ref()
                    .is_some_and(|code| in_order(code, hidden))
        })
}

/// Whether [`holds_one_of`] could be so of a field that holds `value`, whatever
/// the field tells of itself.
pub(super) fn may_hold_one_of(values: &[String], value: &str) -> bool {
    let value = value.trim();
    !value.is_empty()
        && values
            .iter()
            .any(|hidden| hidden == value || is_one_character(value) && hidden.contains(value))
}

/// Whether `code`, which boxes hold together, is `hidden` or enough of it to
/// tell it from other numbers: the page may have filled only some of the
/// boxes again.
fn in_order(code: &str, hidden: &str) -> bool {
    let code: Vec<char> = code.chars().filter(|one| !one.is_whitespace()).collect();
    let mut length = 0;
    let mut hidden = hidden.chars().inspect(|_| length += 1);
    let found = code.iter().all(|one| hidden.any(|other| other == *one));
    hidden.for_each(drop);
    found && length > 1 && code.len() >= length.min(SHORTEST_SOUGHT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::person::reading::FieldPart;

    const KEPT: CursorField = CursorField {
        kind: FieldKind::Kept,
        parts: Vec::new(),
        kept: None,
        around: None,
        limit: None,
        framed: false,
        boxes: None,
    };
    const OPEN: CursorField = CursorField {
        kind: FieldKind::Open,
        parts: Vec::new(),
        kept: None,
        around: None,
        limit: None,
        framed: false,
        boxes: None,
    };

    #[test]
    fn a_character_is_typed_and_a_command_types_nothing() {
        let (down, up) = strokes(key("a").unwrap(), Modifiers::default());
        assert_eq!(down.r#type, DispatchKeyEventType::KeyDown);
        assert_eq!(down.text.as_deref(), Some("a"));
        assert_eq!(up.r#type, DispatchKeyEventType::KeyUp);
        assert_eq!(up.text, None);

        let select_all = Modifiers::new(false, true, false, false);
        let (down, _) = strokes(key("a").unwrap(), select_all);
        assert_eq!(down.r#type, DispatchKeyEventType::RawKeyDown);
        assert_eq!(down.text, None);
        assert_eq!(down.modifiers, Some(2));

        // Shift types: it is a command of nothing.
        assert!(!Modifiers::new(true, false, false, false).command());
        let (down, _) = strokes(
            key("Tab").unwrap(),
            Modifiers::new(true, false, false, false),
        );
        assert_eq!(down.modifiers, Some(8));
    }

    #[test]
    fn enter_says_what_a_form_listens_for() {
        let (down, _) = strokes(key("Enter").unwrap(), Modifiers::default());
        assert_eq!(down.text.as_deref(), Some("\r"));
        assert_eq!(down.windows_virtual_key_code, Some(13));
    }

    #[test]
    fn a_code_is_typed_a_key_at_a_time_and_other_scripts_are_put_in() {
        let digits = Stroke::all_of("123456");
        assert_eq!(digits.len(), 6);
        assert!(digits.iter().all(|digit| matches!(digit, Stroke::Key(_))));
        assert!(matches!(
            Stroke::all_of("aé")[..],
            [Stroke::Key(_), Stroke::Inserted(_)]
        ));
        for whole in ["one\ntwo", &"a".repeat(201)] {
            assert!(
                matches!(&Stroke::all_of(whole)[..], [Stroke::Inserted(text)] if text == whole)
            );
        }
        let typed: String = Stroke::all_of("a é1").iter().map(Stroke::text).collect();
        assert_eq!(typed, "a é1");
    }

    #[test]
    fn what_was_typed_is_kept_by_the_field_it_went_into() {
        let mut typed = Typed::default();
        assert!(!typed.anything());
        for letter in ["h", "u", "n", "t", "r", "r"] {
            typed.add(letter, &KEPT);
        }
        typed.rub_out();
        typed.add("e", &KEPT);
        typed.end_run();
        typed.add("42", &KEPT);
        typed.end_run();
        typed.add("123456", &KEPT);
        assert!(typed.anything());
        assert_eq!(typed.finish().into_values(), ["huntre", "42", "123456"]);
    }

    #[test]
    fn a_password_put_right_part_way_is_kept_as_the_field_holds_it() {
        let mut typed = Typed::default();
        typed.add("huntr2", &KEPT);
        assert!(typed.take_changed());
        typed.end_run();
        assert!(!typed.take_changed(), "nothing was typed since");
        typed.add("e", &KEPT);
        assert!(typed.take_changed());
        typed.held(&CursorField {
            kept: Some("hunter2".into()),
            ..KEPT
        });
        let hidden = typed.finish();
        assert!(!hidden.unseen, "the password is long enough to look for");
        // The one letter that put it right is in too many fields to look for.
        assert_eq!(hidden.into_values(), ["huntr2", "hunter2"]);
    }

    #[test]
    fn a_picture_is_out_where_what_was_typed_cannot_be_looked_for() {
        let unseen = |text: &str, field: &CursorField| {
            let mut typed = Typed::default();
            typed.add(text, field);
            assert_eq!(typed.anything(), field.kind == FieldKind::Kept);
            let hidden = typed.finish();
            (hidden.unseen, hidden.sought().count())
        };
        assert_eq!(unseen("hunter2", &KEPT), (false, 1));
        assert_eq!(unseen("428", &KEPT), (true, 0));
        let boxed = CursorField {
            limit: Some(1),
            ..KEPT
        };
        assert_eq!(unseen("493817", &boxed), (true, 1));
        assert_eq!(unseen("hunter2", &CursorField::UNTOLD), (true, 1));
        let framed = CursorField {
            framed: true,
            ..OPEN
        };
        assert_eq!(unseen("Ada", &framed), (false, 0));
    }

    fn boxed(values: [&str; 6], at: usize) -> CursorField {
        CursorField {
            kept: Some(values[at].into()),
            limit: Some(1),
            boxes: Some(Boxes {
                values: values.map(str::to_owned).to_vec(),
                at,
            }),
            ..KEPT
        }
    }

    #[test]
    fn a_code_typed_box_by_box_is_looked_for_whole() {
        let mut typed = Typed::default();
        let code = ["4", "9", "3", "8", "1", "7"];
        // Out of order, and one of them put right.
        let mut held = [""; 6];
        for (at, digit) in [
            (0, "4"),
            (2, "3"),
            (1, "6"),
            (3, "8"),
            (5, "7"),
            (1, "9"),
            (4, "1"),
        ] {
            typed.add(digit, &boxed(held, at));
            held[at] = digit;
            if typed.take_changed() {
                typed.held(&boxed(held, at));
            }
            typed.end_run();
        }
        assert_eq!(held, code);
        let hidden = typed.finish();
        assert!(hidden.sought().any(|value| value == "493817"));
        assert!(hidden.unseen, "each box shows its digit");
    }

    #[test]
    fn the_last_digit_completes_a_code_whose_page_is_gone_at_once() {
        let mut typed = Typed::default();
        typed.add("7", &boxed(["4", "9", "3", "8", "1", ""], 5));
        assert_eq!(typed.finish().sought().collect::<Vec<_>>(), ["493817"]);
    }

    #[test]
    fn a_second_code_leaves_the_first_looked_for() {
        let mut typed = Typed::default();
        typed.add("493817", &boxed([""; 6], 0));
        typed.add("111222", &boxed([""; 6], 0));
        typed.add("Ada", &OPEN);
        let hidden = typed.finish();
        for code in ["493817", "111222"] {
            assert!(hidden.sought().any(|value| value == code), "{code}");
        }
    }

    #[test]
    fn digits_typed_in_fields_that_tell_nothing_are_looked_for_together() {
        let mut typed = Typed::default();
        for digit in ["4", "9", "3", "8", "1", "7"] {
            typed.add(digit, &CursorField::UNTOLD);
            typed.end_run();
        }
        typed.add("hunter2", &KEPT);
        assert_eq!(
            typed.finish().sought().collect::<Vec<_>>(),
            ["493817", "hunter2"]
        );
    }

    /// A field of a page drawn again, which takes `limit` characters and is
    /// one of the boxes that hold `code`.
    fn drawn(limit: Option<usize>, code: Option<&str>) -> FieldTold {
        FieldTold {
            kind: FieldKind::Kept,
            limit,
            code: code.map(str::to_owned),
        }
    }

    #[test]
    fn a_field_drawn_again_is_known_by_what_it_holds() {
        let values = ["493817".to_owned(), "428".to_owned()];
        let alone = drawn(None, None);
        assert!(holds_one_of(&values, "428", &alone));
        assert!(holds_one_of(&values, "9", &drawn(Some(1), None)));
        assert!(holds_one_of(&values, "9", &drawn(None, Some("493817"))));
        assert!(holds_one_of(&values, "9", &drawn(None, Some("9381"))));
        assert!(holds_one_of(&values, "2", &drawn(None, Some("428"))));
        // A quantity is no digit of a code, and neither is one of several.
        assert!(!holds_one_of(&values, "9", &alone));
        assert!(!holds_one_of(&values, "9", &drawn(None, Some("912"))));
        assert!(!holds_one_of(&values, "3", &drawn(None, Some("3"))));
        assert!(!holds_one_of(&values, "", &drawn(Some(1), None)));
    }

    #[test]
    fn a_code_the_page_spreads_over_fields_is_known_by_its_pieces() {
        let mut typed = Typed::default();
        typed.add("493817", &KEPT);
        let mut hidden = typed.finish();
        hidden.found_in_field("2", &drawn(None, None));
        hidden.found_in_field("3", &drawn(None, None));
        assert!(!hidden.unseen, "the page's own");
        hidden.found_in_field("9", &drawn(None, Some("493817")));
        assert!(hidden.unseen);

        let mut typed = Typed::default();
        typed.add("493817", &KEPT);
        let mut hidden = typed.finish();
        hidden.found_in_field("493", &drawn(None, None));
        assert!(hidden.unseen);
        assert!(holds_one_of(
            &hidden.into_values(),
            "493",
            &drawn(None, None)
        ));
    }

    /// One digit is all a person types in many a field that is no code's.
    #[test]
    fn a_digit_typed_by_itself_is_not_looked_for_elsewhere() {
        for tells in [true, false] {
            let mut typed = Typed::default();
            typed.add("4", &KEPT);
            if tells {
                typed.held(&CursorField {
                    kept: Some("4".into()),
                    ..KEPT
                });
            }
            typed.end_run();
            let values = typed.finish().into_values();
            assert!(!holds_one_of(&values, "4", &drawn(None, None)));
        }
    }

    #[test]
    fn what_a_field_held_before_is_part_of_what_was_typed() {
        let holding = |before: &str, after: &str| CursorField {
            parts: vec![FieldPart {
                reference: "1-a-1".into(),
                room: None,
            }],
            around: Some((before.into(), after.into())),
            ..KEPT
        };
        // A key at a time, one of them taken back.
        let mut typed = Typed::default();
        typed.add("49", &KEPT);
        typed.end_run();
        typed.add("3", &holding("49", ""));
        typed.add("9", &holding("493", ""));
        typed.rub_out();
        typed.add("817", &holding("493", ""));
        let hidden = typed.finish();
        let sought: Vec<_> = hidden.sought().collect();
        assert!(sought.contains(&&"493817".to_owned()), "{sought:?}");
        assert!(!sought.contains(&&"4939".to_owned()), "{sought:?}");
    }

    #[test]
    fn an_ordinary_field_leaves_nothing_behind_and_parts_what_is_kept() {
        let mut typed = Typed::default();
        typed.add("ada@example.org", &OPEN);
        typed.rub_out();
        assert!(!typed.anything());
        typed.add("hunter2", &KEPT);
        typed.add("Ada", &OPEN);
        typed.add("493817", &KEPT);
        assert_eq!(typed.finish().into_values(), ["hunter2", "493817"]);
    }
}
