//! Whether a call's streamed arguments can still be finished.
//!
//! A call waiting behind others must not start once a later call's arguments
//! are known to be beyond repair, and the finished arguments are read by
//! `serde_json`. It reads only whole text: at every fragment it would start
//! again from the beginning, and it calls text unfinished that no ending could
//! mend, such as `"\uZ`. So this follows what `serde_json` accepts as a
//! `Value` a byte at a time, its limits on numbers, surrogates and nesting
//! among them, and the tests hold the two together.

use serde_json::Value;

/// How deep `serde_json` reads arrays and objects inside each other.
const MOST_NESTED: usize = 127;

/// Follows one call's arguments as their fragments arrive, reading each byte
/// once however long they grow.
#[derive(Default)]
pub(crate) struct ArgumentReader {
    /// How much of the arguments has been read.
    read: usize,
    /// What the text is inside of, outermost first.
    inside: Vec<Inside>,
    at: At,
    /// The arguments went wrong, and there is nothing more to follow.
    lost: bool,
}

#[derive(Clone, Copy)]
enum Inside {
    Array,
    Object,
}

/// What may come next.
#[derive(Clone, Copy, Default)]
enum At {
    #[default]
    Value,
    /// An item, or the end of the array that has just opened.
    FirstItem,
    /// A key, or the end of the object that has just opened.
    FirstKey,
    Key,
    Colon,
    AfterValue,
    /// The rest of `true`, `false` or `null`.
    Literal(&'static [u8]),
    /// The rest of the number that starts here.
    Number(usize),
    Text(Text, Kind),
}

/// Whose text a string is.
#[derive(Clone, Copy)]
enum Kind {
    Key,
    Value,
}

#[derive(Clone, Copy)]
enum Text {
    Characters,
    /// After a backslash.
    Escape,
    /// Inside `\uXXXX`: the digits so far, and whether they must be the second
    /// half of a surrogate pair.
    Unicode {
        digits: u8,
        unit: u16,
        second_half: bool,
    },
    /// The first half of a surrogate pair has ended: `\`, then `u`.
    SecondHalf {
        backslash: bool,
    },
}

impl ArgumentReader {
    /// Read on to the end of `so_far`, the arguments as they now stand. Gives
    /// what is wrong with them as soon as no later fragment could make them
    /// valid. Text that may only be unfinished gives nothing.
    pub fn read(&mut self, so_far: &str) -> Option<serde_json::Error> {
        let text = so_far.as_bytes();
        while !self.lost && self.read < text.len() {
            match self.next(text) {
                Some(at) => self.at = at,
                None => return self.lost_at(&text[..=self.read]),
            }
            self.read += 1;
        }
        if let At::Number(from) = self.at
            && !self.lost
            && !may_become_a_number(&text[from..])
        {
            return self.lost_at(text);
        }
        None
    }

    /// What `serde_json` says of `text`, whose last byte spoils it.
    fn lost_at(&mut self, text: &[u8]) -> Option<serde_json::Error> {
        self.lost = true;
        // It looks at an escape only once all its digits are there.
        let padded = [text, b"0000"].concat();
        serde_json::from_slice::<Value>(&padded)
            .err()
            .filter(|error| !error.is_eof())
    }

    /// What may follow the next byte, or nothing where it can't stand there.
    fn next(&mut self, text: &[u8]) -> Option<At> {
        let byte = text[self.read];
        match self.at {
            At::Text(part, kind) => part.next(byte, kind),
            At::Literal(rest) => match rest {
                [only] if *only == byte => Some(At::AfterValue),
                [first, rest @ ..] if *first == byte => Some(At::Literal(rest)),
                _ => None,
            },
            At::Number(from) => match byte {
                b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E' => Some(self.at),
                _ if is_number(&text[from..self.read]) => self.after_value(byte),
                _ => None,
            },
            at if matches!(byte, b' ' | b'\n' | b'\t' | b'\r') => Some(at),
            At::FirstItem if byte == b']' => self.close(),
            At::FirstKey if byte == b'}' => self.close(),
            At::Value | At::FirstItem => match byte {
                b'{' => self.open(Inside::Object, At::FirstKey),
                b'[' => self.open(Inside::Array, At::FirstItem),
                b'"' => Some(At::Text(Text::Characters, Kind::Value)),
                b't' => Some(At::Literal(b"rue")),
                b'f' => Some(At::Literal(b"alse")),
                b'n' => Some(At::Literal(b"ull")),
                b'-' | b'0'..=b'9' => Some(At::Number(self.read)),
                _ => None,
            },
            At::Key | At::FirstKey => {
                (byte == b'"').then_some(At::Text(Text::Characters, Kind::Key))
            }
            At::Colon => (byte == b':').then_some(At::Value),
            At::AfterValue => self.after_value(byte),
        }
    }

    fn after_value(&mut self, byte: u8) -> Option<At> {
        match (byte, self.inside.last()) {
            (b' ' | b'\n' | b'\t' | b'\r', _) => Some(At::AfterValue),
            (b',', Some(Inside::Object)) => Some(At::Key),
            (b',', Some(Inside::Array)) => Some(At::Value),
            (b'}', Some(Inside::Object)) | (b']', Some(Inside::Array)) => self.close(),
            _ => None,
        }
    }

    fn open(&mut self, inside: Inside, first: At) -> Option<At> {
        self.inside.push(inside);
        (self.inside.len() <= MOST_NESTED).then_some(first)
    }

    fn close(&mut self) -> Option<At> {
        self.inside.pop();
        Some(At::AfterValue)
    }
}

impl Text {
    fn next(self, byte: u8, kind: Kind) -> Option<At> {
        let part = match self {
            Self::Characters => match byte {
                b'"' => {
                    return Some(match kind {
                        Kind::Key => At::Colon,
                        Kind::Value => At::AfterValue,
                    });
                }
                b'\\' => Self::Escape,
                0..0x20 => return None,
                _ => Self::Characters,
            },
            Self::Escape => match byte {
                b'u' => Self::unicode(false),
                b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => Self::Characters,
                _ => return None,
            },
            Self::Unicode {
                digits,
                unit,
                second_half,
            } => {
                let digit = u16::try_from(char::from(byte).to_digit(16)?).ok()?;
                let (digits, unit) = (digits + 1, unit << 4 | digit);
                // The first two digits tell a surrogate, and which half.
                let fits = match digits {
                    1 => !second_half || unit == 0xd,
                    2 => second_half == (0xdc..=0xdf).contains(&unit),
                    _ => true,
                };
                match digits {
                    _ if !fits => return None,
                    4 if (0xd800..=0xdbff).contains(&unit) => Self::SecondHalf { backslash: false },
                    4 => Self::Characters,
                    _ => Self::Unicode {
                        digits,
                        unit,
                        second_half,
                    },
                }
            }
            Self::SecondHalf { backslash: false } if byte == b'\\' => {
                Self::SecondHalf { backslash: true }
            }
            Self::SecondHalf { backslash: true } if byte == b'u' => Self::unicode(true),
            Self::SecondHalf { .. } => return None,
        };
        Some(At::Text(part, kind))
    }

    fn unicode(second_half: bool) -> Self {
        Self::Unicode {
            digits: 0,
            unit: 0,
            second_half,
        }
    }
}

fn is_number(text: &[u8]) -> bool {
    serde_json::from_slice::<Value>(text).is_ok()
}

/// Whether some ending makes `text` a number `serde_json` can hold. A number
/// too large as it stands can still be given a negative exponent.
fn may_become_a_number(text: &[u8]) -> bool {
    ["", "0", "0e-99999", "-99999", "99999"]
        .iter()
        .any(|ending| is_number(&[text, ending.as_bytes()].concat()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How much of `text` has been read, a character at a time, when it is
    /// known to be beyond repair.
    fn lost_after(text: &str) -> Option<&str> {
        let mut reader = ArgumentReader::default();
        text.char_indices()
            .map(|(at, next)| &text[..at + next.len_utf8()])
            .find(|so_far| reader.read(so_far).is_some())
    }

    const VALID: [&str; 6] = [
        r#" {"path":"notes ]}\n\"é\ud83d\ude00\u00e9\uD7ff\ue000","n":[-1.5e+3,0,{"a":null}, true],"o":{}} "#,
        "{}",
        r#"{"a":[[],[1,false],{"b":{"c":"\\\/\b\f\r\t"}}],"":-0.0E-1}"#,
        r#"{"n":0e9999,"m":1e-9999,"k":123456789012345678901234567890}"#,
        "[1]",
        "\n\"text\"\r\t",
    ];

    /// Every beginning of valid arguments may still be finished, wherever a
    /// fragment ends.
    #[test]
    fn what_can_be_finished_is_never_lost() {
        let long = format!("{{\"n\":1{}e-400}}", "0".repeat(400));
        let deep = "[".repeat(MOST_NESTED) + &"]".repeat(MOST_NESTED);
        for valid in VALID.into_iter().chain([&*long, &*deep]) {
            serde_json::from_str::<Value>(valid).unwrap();
            assert_eq!(lost_after(valid), None, "{valid}");
        }
    }

    /// Text that parts from valid arguments is known at the character that
    /// does it.
    #[test]
    fn arguments_are_lost_at_the_character_nothing_can_follow() {
        let deep = "[".repeat(MOST_NESTED);
        for (start, wrong) in [
            (r#"{"page":"#, "]"),
            (r#"{"page":1"#, "]"),
            (r#"{"page""#, ","),
            (r#"{"#, "p"),
            (r#"{"page":1}"#, "{"),
            (r#"{"page":1,"#, "}"),
            (r#"{"page":[1,"#, "]"),
            (r#"{"page":"a"#, "\n"),
            (r#"{"page":t"#, "o"),
            ("", "]"),
            ("", "é"),
            (r#"{"page":"\"#, "x"),
            (r#"{"page":"\u"#, "Z"),
            (r#"{"page":"\u00e"#, "\""),
            (r#"{"page":"\ud"#, "c"),
            (r#"{"page":"\ud83d"#, "x"),
            (r#"{"page":"\ud83d\"#, "n"),
            (r#"{"page":"\ud83d\u"#, "0"),
            (r#"{"page":"\ud83d\ud"#, "8"),
            (r#"{"page":1e30"#, "9"),
            (r#"{"page":0"#, "1"),
            (r#"{"page":1"#, "-"),
            (r#"{"page":1."#, "e"),
            (r#"{"page":1."#, "}"),
            (r#"{"page":-"#, ","),
            (&deep, "["),
        ] {
            let whole = format!("{start}{wrong}");
            assert_eq!(lost_after(&whole), Some(&*whole));
        }
        // A number too large is mended by an exponent, until it has ended.
        let long = format!("{{\"n\":1{}", "0".repeat(400));
        assert_eq!(lost_after(&long), None);
        let ended = format!("{long}}}");
        assert_eq!(lost_after(&ended), Some(&*ended));
    }

    /// The reader and `serde_json` agree over every small change to valid
    /// arguments: what one reads the other never loses, and what it cannot
    /// read, though whole, is lost.
    #[test]
    fn the_reader_loses_what_serde_json_cannot_read() {
        let bytes = br#"{}[]",:\u0dD8cCeE.+-19tfn aZ"#;
        for valid in VALID {
            for at in (0..valid.len()).filter(|at| valid.is_char_boundary(*at)) {
                let (start, end) = valid.split_at(at);
                let rest = end.chars().next().map_or(0, char::len_utf8);
                let changed = bytes.iter().map(|byte| char::from(*byte)).flat_map(|new| {
                    [
                        format!("{start}{new}{end}"),
                        format!("{start}{new}{}", &end[rest..]),
                    ]
                });
                for text in changed.chain([format!("{start}{}", &end[rest..])]) {
                    let lost = lost_after(&text);
                    match serde_json::from_str::<Value>(&text) {
                        Ok(_) => assert_eq!(lost, None, "{text}"),
                        // A space after them ends a number that ends the text.
                        Err(error) if !error.is_eof() => {
                            assert!(lost_after(&format!("{text} ")).is_some(), "{text}: {error}");
                        }
                        Err(_) => {}
                    }
                }
            }
        }
    }
}
