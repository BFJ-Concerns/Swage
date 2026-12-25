//! Keys as Chromium takes them, and what the person has typed with them.

use chromiumoxide::cdp::browser_protocol::input::{
    DispatchKeyEventParams, DispatchKeyEventType, InsertTextParams,
};
use chromiumoxide::error::CdpError;
use chromiumoxide::keys::{KeyDefinition, get_key_definition};
use chromiumoxide::{Command, Page};

use super::reading::FieldKind;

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
/// off typing in it, which corrections make something else than any run. The
/// page may show any of it again, and the agent is given none of it.
#[derive(Default)]
pub(super) struct Typed {
    run: String,
    runs: Vec<String>,
    /// Whether the field with the cursor has changed since it was last read.
    changed: bool,
    anything: bool,
}

/// Runs shorter than this are too common in a page's own words to look for
/// there. The fields they were typed in are still kept from the agent.
const SHORTEST_KEPT_RUN: usize = 4;

impl Typed {
    /// `text` was typed in a field of `kind`.
    pub(super) fn add(&mut self, text: &str, kind: FieldKind) {
        if kind == FieldKind::Open {
            self.end_run();
            return;
        }
        self.anything |= !text.is_empty();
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

    /// A field for a password or a code holds `value`.
    pub(super) fn held(&mut self, value: &str) {
        self.anything |= !value.is_empty();
        self.keep(value);
    }

    /// What is typed next goes somewhere else.
    pub(super) fn end_run(&mut self) {
        let run = std::mem::take(&mut self.run);
        self.keep(&run);
    }

    fn keep(&mut self, run: &str) {
        let run = run.trim();
        if run.chars().count() >= SHORTEST_KEPT_RUN && !self.runs.iter().any(|kept| kept == run) {
            self.runs.push(run.to_owned());
        }
    }

    pub(super) fn anything(&self) -> bool {
        self.anything
    }

    pub(super) fn into_runs(mut self) -> Vec<String> {
        self.end_run();
        self.runs
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            typed.add(letter, FieldKind::Kept);
        }
        typed.rub_out();
        typed.add("e", FieldKind::Kept);
        typed.end_run();
        typed.add("42", FieldKind::Kept);
        typed.end_run();
        typed.add("123456", FieldKind::Kept);
        assert!(typed.anything());
        assert_eq!(typed.into_runs(), ["huntre", "123456"]);
    }

    #[test]
    fn a_password_put_right_part_way_is_kept_as_the_field_holds_it() {
        let mut typed = Typed::default();
        typed.add("huntr2", FieldKind::Kept);
        assert!(typed.take_changed());
        typed.end_run();
        assert!(!typed.take_changed(), "nothing was typed since");
        typed.add("e", FieldKind::Kept);
        assert!(typed.take_changed());
        typed.held("hunter2");
        assert_eq!(typed.into_runs(), ["huntr2", "hunter2"]);
    }

    #[test]
    fn a_short_run_still_says_that_something_was_typed() {
        let mut typed = Typed::default();
        typed.add("42", FieldKind::Kept);
        assert!(typed.anything());
        assert!(typed.into_runs().is_empty());
    }

    #[test]
    fn an_ordinary_field_leaves_nothing_behind_and_parts_what_is_kept() {
        let mut typed = Typed::default();
        typed.add("ada@example.org", FieldKind::Open);
        typed.rub_out();
        assert!(!typed.anything());
        typed.add("hunter2", FieldKind::Kept);
        typed.add("Ada", FieldKind::Open);
        typed.add("493817", FieldKind::Kept);
        assert_eq!(typed.into_runs(), ["hunter2", "493817"]);
    }
}
