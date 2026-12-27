//! Whether the end of a live reply could still become a registered JSON
//! document. Serde reads the text and the registered document steers it: the
//! reading stops at the first thing that document could not hold, so
//! unrelated JSON is let go at once.

use std::cell::Cell;
use std::fmt;

use serde::de::{
    Deserialize, DeserializeSeed, Deserializer, Error, IgnoredAny, MapAccess, SeqAccess, Visitor,
};
use serde_json::Value;

use super::{equivalent, same_text};

/// Where the earliest object or array begins that `text` ends inside and that
/// could still become one of `documents`, or the end of `text` where none
/// could.
///
/// A name written twice in an object keeps its last value. An object whose
/// names all belong to the registered one can therefore still become it
/// whatever its values are, until it closes or uses another name.
pub(super) fn unfinished_registered_document(text: &str, documents: &[Value]) -> usize {
    if documents.is_empty() {
        return text.len();
    }
    text.match_indices(['{', '['])
        .map(|(start, _)| start)
        .find(|&start| {
            documents
                .iter()
                .any(|document| could_become(&text[start..], document))
        })
        .unwrap_or(text.len())
}

fn could_become(text: &str, document: &Value) -> bool {
    // An escape or an empty name can put a quote here too. Both readings
    // must allow the text before it is held.
    read(text, document, false).is_some_and(|error| error.is_eof())
        && read(&format!("{text}\""), document, true).is_none_or(|error| !error.is_data())
}

/// Read the document `text` opens, `closed` where a quote was added to end a
/// string left open. Serde then hands over as much of the string as came.
fn read(text: &str, document: &Value, closed: bool) -> Option<serde_json::Error> {
    let unsettled = Cell::new(false);
    Expected {
        value: document,
        closed,
        unsettled: &unsettled,
    }
    .deserialize(&mut serde_json::Deserializer::from_str(text))
    .err()
}

/// Reads one value, refusing whatever could not lead to `value`.
#[derive(Clone, Copy)]
struct Expected<'a> {
    value: &'a Value,
    closed: bool,
    // The last thing read differs, and only more of it could mend that.
    unsettled: &'a Cell<bool>,
}

impl Expected<'_> {
    /// Something follows the last thing read, so it has all its characters.
    fn settle<E: Error>(&self) -> Result<(), E> {
        if self.unsettled.get() {
            return Err(E::custom("not the registered document"));
        }
        Ok(())
    }

    fn check<E: Error>(&self, equal: bool, may_grow: bool) -> Result<(), E> {
        self.unsettled.set(!equal);
        if equal || may_grow {
            return Ok(());
        }
        self.settle()
    }

    fn number<E: Error>(&self, number: Value) -> Result<(), E> {
        self.check(number == *self.value, self.value.is_number())
    }
}

impl<'de> DeserializeSeed<'de> for Expected<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Expected<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the registered document")
    }

    fn visit_bool<E: Error>(self, value: bool) -> Result<(), E> {
        self.check(*self.value == value, false)
    }

    fn visit_unit<E: Error>(self) -> Result<(), E> {
        self.check(self.value.is_null(), false)
    }

    fn visit_i64<E: Error>(self, value: i64) -> Result<(), E> {
        self.number(value.into())
    }

    fn visit_u64<E: Error>(self, value: u64) -> Result<(), E> {
        self.number(value.into())
    }

    fn visit_f64<E: Error>(self, value: f64) -> Result<(), E> {
        self.number(value.into())
    }

    fn visit_str<E: Error>(self, value: &str) -> Result<(), E> {
        let Some(registered) = self.value.as_str() else {
            return self.check(false, false);
        };
        self.check(
            same_text(value, registered, 0),
            self.closed && could_begin(value, registered),
        )
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<(), A::Error> {
        let Some(registered) = self.value.as_array() else {
            return self.check(false, false);
        };
        for value in registered {
            if items
                .next_element_seed(Expected { value, ..self })?
                .is_none()
            {
                return self.check(false, false);
            }
            if self.unsettled.get() {
                items.next_element_seed(NothingMore {
                    closed: self.closed,
                })?;
                return self.settle();
            }
        }
        items
            .next_element_seed(NothingMore {
                closed: self.closed,
            })
            .map(|_| ())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut members: A) -> Result<(), A::Error> {
        let Some(registered) = self.value.as_object() else {
            return self.check(false, false);
        };
        let mut read = serde_json::Map::new();
        while let Some(name) = members.next_key::<String>()? {
            let known = registered.contains_key(&name)
                || (name.contains(['%', '+'])
                    && registered.keys().any(|key| same_text(&name, key, 0)));
            self.check(
                known,
                self.closed && registered.keys().any(|key| could_begin(&name, key)),
            )?;
            let value = members.next_value::<Value>()?;
            self.settle()?;
            read.insert(name, value);
            if read.len() > registered.len() {
                return self.check(false, false);
            }
        }
        self.check(equivalent(&Value::Object(read), self.value), false)
    }
}

/// Refuses a value as soon as it begins. An added quote can itself begin one,
/// so with it the value is only read: the reading without it has refused any
/// that the text began.
struct NothingMore {
    closed: bool,
}

impl<'de> DeserializeSeed<'de> for NothingMore {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        if self.closed {
            return IgnoredAny::deserialize(deserializer).map(|_| ());
        }
        Err(D::Error::custom("not the registered document"))
    }
}

/// Whether more characters could make `text` the registered string. Its own
/// spelling settles that up to the first character that may be an encoding.
fn could_begin(text: &str, registered: &str) -> bool {
    let plain = text.split(['%', '+', '\\']).next().unwrap_or_default();
    registered.starts_with(plain)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `value` with the space JSON allows between everything.
    fn spaced(value: &Value) -> String {
        let join = |items: Vec<String>| items.join(" , ");
        match value {
            Value::Array(items) => format!("[ {} ]", join(items.iter().map(spaced).collect())),
            Value::Object(members) => {
                let member = |(name, value): (&String, &Value)| {
                    format!("{} : {}", Value::from(name.as_str()), spaced(value))
                };
                format!("{{ {} }}", join(members.iter().map(member).collect()))
            }
            _ => value.to_string(),
        }
    }

    #[test]
    fn every_beginning_of_a_registered_document_is_held() {
        let leaves = [
            r#""credential""#,
            r#""""#,
            r#""a\"\\é\n""#,
            "-12.5",
            "70",
            "true",
            "null",
            "[]",
            "{}",
            "[[]]",
            "[{}]",
            r#"{"":[]}"#,
            r#"{"k":{}}"#,
        ];
        for first in leaves {
            for second in leaves {
                for document in [
                    format!("[{first},{second}]"),
                    format!("[[{first}],{second},[]]"),
                    format!(r#"{{"a":{first},"b":[{second}]}}"#),
                    format!(r#"[{{"a":{first}}},{second}]"#),
                ] {
                    let document: Value = serde_json::from_str(&document).unwrap();
                    let registered = std::slice::from_ref(&document);
                    for text in [
                        document.to_string(),
                        spaced(&document),
                        serde_json::to_string_pretty(&document).unwrap(),
                    ] {
                        for (end, _) in text.char_indices().skip(1) {
                            let begun = &text[..end];
                            assert_eq!(
                                unfinished_registered_document(begun, registered),
                                0,
                                "{begun} begins {document}"
                            );
                        }
                    }
                }
            }
        }
    }
}
