//! Keys as Chromium takes them, and what the person has typed with them.

use chromiumoxide::cdp::browser_protocol::input::{
    DispatchKeyEventParams, DispatchKeyEventType, InsertTextParams,
};
use chromiumoxide::error::CdpError;
use chromiumoxide::keys::{KeyDefinition, get_key_definition};
use chromiumoxide::{Command, Page};

use super::reading::{CursorField, FieldKind};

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

/// The commands that type `text` where the page's cursor is. Each character
/// is a key press of its own, which a page of separate boxes for the digits
/// of a code moves along by; one no key gives, and long text, is put in as an
/// input method puts it.
pub(super) enum Typing {
    Keys(Vec<TypedCharacter>),
    Whole(InsertTextParams),
}

pub(super) enum TypedCharacter {
    Key(&'static KeyDefinition),
    Inserted(InsertTextParams),
}

impl Typing {
    pub(super) fn of(text: &str) -> Self {
        if text.contains(['\n', '\r']) || text.chars().count() > TYPED_CHARACTERS {
            return Self::Whole(InsertTextParams::new(text));
        }
        Self::Keys(
            text.chars()
                .map(|character| {
                    let character = character.to_string();
                    match key(&character) {
                        Some(key) => TypedCharacter::Key(key),
                        None => TypedCharacter::Inserted(InsertTextParams::new(character)),
                    }
                })
                .collect(),
        )
    }
}

pub(super) async fn type_on(page: &Page, typing: Typing) -> Result<(), CdpError> {
    match typing {
        Typing::Whole(text) => send(page, text).await,
        Typing::Keys(characters) => {
            for character in characters {
                match character {
                    TypedCharacter::Key(key) => press(page, key, Modifiers::default()).await?,
                    TypedCharacter::Inserted(text) => send(page, text).await?,
                }
            }
            Ok(())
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
    runs: Vec<String>,
    /// Whether the field with the cursor has changed since it was last read.
    changed: bool,
    anything: bool,
    /// Whether some of it could be in a picture of the page with nothing to
    /// tell that it is: it is too short to look for, or a frame has it.
    unseen: bool,
}

/// Runs shorter than this are too common in a page's own words to look for
/// there. The fields they were typed in are still kept from the agent, and
/// no picture is taken of the page.
const SHORTEST_SOUGHT: usize = 4;

impl Typed {
    /// `text` was typed in `field`.
    pub(super) fn add(&mut self, text: &str, field: &CursorField) {
        if field.kind == FieldKind::Open {
            self.end_run();
            return;
        }
        self.anything |= !text.is_empty();
        // A box for each digit of a code shows the digit by itself.
        self.unseen |= field.framed || field.room.is_some_and(|room| room < SHORTEST_SOUGHT);
        self.changed = true;
        self.run.push_str(text);
    }

    /// A character was taken back.
    pub(super) fn rub_out(&mut self) {
        self.run.pop();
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

    /// The field typed in, one for a password or a code, holds `value` as the
    /// person leaves off typing in it.
    pub(super) fn held(&mut self, value: &str) {
        self.anything |= !value.is_empty();
        if !value.trim().is_empty() {
            // The run may be no more than what put the value right.
            let run = std::mem::take(&mut self.run);
            self.keep(&run);
        }
        self.keep_and_judge(value);
    }

    /// What is typed next goes somewhere else.
    pub(super) fn end_run(&mut self) {
        let run = std::mem::take(&mut self.run);
        self.keep_and_judge(&run);
    }

    fn keep_and_judge(&mut self, value: &str) {
        self.unseen |= (1..SHORTEST_SOUGHT).contains(&value.trim().chars().count());
        self.keep(value);
    }

    fn keep(&mut self, run: &str) {
        let run = run.trim();
        if !run.is_empty() && !self.runs.iter().any(|kept| kept == run) {
            self.runs.push(run.to_owned());
        }
    }

    pub(super) fn anything(&self) -> bool {
        self.anything
    }

    /// All of it, now that the person is done with the page.
    pub(super) fn finish(mut self) -> Hidden {
        self.end_run();
        Hidden {
            values: self.runs,
            unseen: self.unseen,
        }
    }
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

    /// A field that is kept holds `value`, which may be one character of a
    /// code the page spread over several.
    pub(super) fn found_in_field(&mut self, value: &str) {
        let value = value.trim();
        if !value.is_empty()
            && value.chars().count() < SHORTEST_SOUGHT
            && self.values.iter().any(|typed| typed.contains(value))
        {
            self.unseen = true;
            self.values.push(value.to_owned());
        }
    }

    pub(super) fn into_values(self) -> Vec<String> {
        self.values
    }
}

/// Whether a field that takes `room` characters and holds `value` holds one
/// of `values`, or a character of one in a box of its own.
pub(super) fn holds_one_of(values: &[String], value: &str, room: Option<usize>) -> bool {
    let value = value.trim();
    !value.is_empty()
        && values
            .iter()
            .any(|hidden| hidden == value || room == Some(1) && hidden.contains(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEPT: CursorField = CursorField {
        kind: FieldKind::Kept,
        kept: None,
        room: None,
        framed: false,
    };
    const OPEN: CursorField = CursorField {
        kind: FieldKind::Open,
        ..KEPT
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
        let Typing::Keys(digits) = Typing::of("123456") else {
            panic!("a code is short");
        };
        assert_eq!(digits.len(), 6);
        assert!(
            digits
                .iter()
                .all(|digit| matches!(digit, TypedCharacter::Key(_)))
        );
        let Typing::Keys(letters) = Typing::of("aé") else {
            panic!("two letters are short");
        };
        assert!(matches!(letters[0], TypedCharacter::Key(_)));
        assert!(matches!(letters[1], TypedCharacter::Inserted(_)));
        assert!(matches!(Typing::of("one\ntwo"), Typing::Whole(_)));
        assert!(matches!(Typing::of(&"a".repeat(201)), Typing::Whole(_)));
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
        typed.held("hunter2");
        let hidden = typed.finish();
        assert!(!hidden.unseen, "the password is long enough to look for");
        assert_eq!(hidden.into_values(), ["huntr2", "e", "hunter2"]);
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
            room: Some(1),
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

    #[test]
    fn a_field_drawn_again_is_known_by_what_it_holds() {
        let values = ["493817".to_owned(), "428".to_owned()];
        assert!(holds_one_of(&values, "428", None));
        assert!(holds_one_of(&values, "9", Some(1)));
        // A quantity is no digit of a code.
        assert!(!holds_one_of(&values, "9", None));
        assert!(!holds_one_of(&values, "", Some(1)));
    }

    #[test]
    fn a_code_spread_over_fields_with_no_limit_is_known_by_its_pieces() {
        let mut typed = Typed::default();
        typed.add("493817", &KEPT);
        let mut hidden = typed.finish();
        hidden.found_in_field("2");
        assert!(!hidden.unseen, "the page's own");
        hidden.found_in_field("9");
        assert!(hidden.unseen);
        assert!(holds_one_of(&hidden.into_values(), "9", None));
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
