use std::collections::BTreeMap;

use super::skip_whitespace_and_comments;

/// Index every top-level member before reading declarations. Only a complete
/// index can distinguish a missing field from one hidden behind an unreadable key.
pub(super) struct Fields<'a>(BTreeMap<String, &'a str>);

impl<'a> Fields<'a> {
    pub(super) fn parse(object: &'a str) -> Result<Self, String> {
        let mut fields = BTreeMap::new();
        let mut index = 1;
        loop {
            index += skip_whitespace_and_comments(&object[index..]);
            if object.as_bytes().get(index) == Some(&b'}') {
                return Ok(Self(fields));
            }
            let (key, key_len) = meta_key(&object[index..])
                .map_err(|reason| format!("workflow meta key at byte {index}: {reason}"))?;
            index += key_len;
            index += skip_whitespace_and_comments(&object[index..]);
            if object.as_bytes().get(index) != Some(&b':') {
                return Err(format!("workflow meta key {key:?} must be followed by ':'"));
            }
            index += 1;
            index += skip_whitespace_and_comments(&object[index..]);
            let (end, delimiter) = skip_meta_value(object, index)
                .map_err(|reason| format!("workflow meta value for {key:?}: {reason}"))?;
            if end == index {
                return Err(format!("workflow meta key {key:?} needs a value"));
            }
            if fields.contains_key(&key) {
                return Err(format!("duplicate workflow meta key {key:?}"));
            }
            fields.insert(key, &object[index..end]);
            match object.as_bytes().get(delimiter) {
                Some(b',') => index = delimiter + 1,
                Some(b'}') => return Ok(Self(fields)),
                _ => return Err("workflow meta member must end with ',' or '}'".into()),
            }
        }
    }

    pub(super) fn string(&self, key: &str) -> Option<String> {
        serde_json::from_str(self.0.get(key)?).ok()
    }

    /// Structured declarations are JSON inside the portable object literal.
    pub(super) fn json<T: serde::de::DeserializeOwned>(
        &self,
        key: &str,
    ) -> Result<Option<T>, String> {
        self.0
            .get(key)
            .map(|value| serde_json::from_str(value))
            .transpose()
            .map_err(|error| format!("invalid workflow meta {key}: {error}"))
    }
}

/// A portable key is a JSON string or an ASCII identifier with JavaScript's
/// `_` and `$` characters. Return its decoded name and width in source bytes.
fn meta_key(source: &str) -> Result<(String, usize), String> {
    if source.starts_with('"') {
        let mut strings = serde_json::Deserializer::from_str(source).into_iter::<String>();
        let key = strings
            .next()
            .expect("opening quote starts a token")
            .map_err(|error| error.to_string())?;
        return Ok((key, strings.byte_offset()));
    }
    let mut bytes = source.bytes();
    if !bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || matches!(b, b'_' | b'$'))
    {
        return Err("expected a bare ASCII identifier or a double-quoted JSON string".into());
    }
    let len = 1 + bytes
        .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$'))
        .count();
    Ok((source[..len].to_owned(), len))
}

/// Return the end of the value (before trailing trivia) and the byte offset
/// of its separating comma or the header's closing brace.
fn skip_meta_value(source: &str, start: usize) -> Result<(usize, usize), &'static str> {
    let bytes = source.as_bytes();
    let mut index = start;
    let mut end = start;
    let mut depth = 0usize;
    while let Some(byte) = bytes.get(index) {
        match *byte {
            b'/' if matches!(bytes.get(index + 1), Some(b'/' | b'*')) => {
                let skipped = skip_whitespace_and_comments(&source[index..]);
                if skipped == 0 {
                    return Err("unterminated comment");
                }
                index += skipped;
                continue;
            }
            b'/' => return Err("expressions containing '/' are unsupported"),
            b':' if depth == 0 => return Err("expected a comma between members"),
            space if space.is_ascii_whitespace() => {
                index += 1;
                continue;
            }
            b'"' | b'\'' | b'`' => {
                let quote = *byte;
                index += 1;
                while let Some(byte) = bytes.get(index) {
                    if *byte == b'\\' {
                        index += 2;
                    } else if *byte == b'$' && quote == b'`' && bytes.get(index + 1) == Some(&b'{')
                    {
                        return Err("template interpolation is unsupported");
                    } else if *byte == quote {
                        index += 1;
                        break;
                    } else {
                        index += 1;
                    }
                }
                end = index;
                continue;
            }
            b'{' | b'[' | b'(' => depth += 1,
            b'}' | b']' | b')' if depth > 0 => depth -= 1,
            b'}' | b',' if depth == 0 => return Ok((end, index)),
            _ => {}
        }
        index += 1;
        end = index;
    }
    Err("expected a comma or closing brace")
}
