/// Match the bodies of quoted words, leaving the surrounding quotes and
/// command intact. Generate the spellings from the registered value. Never
/// interpret unrelated prose as shell syntax or execute an expansion.
pub(super) fn spellings(value: &str, mut add: impl FnMut(String)) {
    if value.contains('\'') {
        add(value.replace('\'', r"'\''"));
        add(value.replace('\'', r#"'"'"'"#));
    }
    // Git's --sq-quote and command traces break out of single quotes
    // for both apostrophes and exclamation marks in the same word.
    if value.contains('!') {
        add(value.replace('\'', r"'\''").replace('!', r"'\!'"));
    }
    if value.chars().any(|ch| ch.is_ascii_control()) {
        add(adjacent_quotes(value, false));
    }
    let mut word = String::new();
    let mut double = String::new();
    let mut ansi = String::new();
    let mut after_assignment = false;
    for (index, ch) in value.char_indices() {
        // Bash printf %q uses a backslash for shell metacharacters in
        // printable words. Tilde and comment expansion depend on position.
        if word_escape(ch, after_assignment) || (index == 0 && matches!(ch, '#' | '~')) {
            word.push('\\');
        }
        word.push(ch);
        after_assignment = matches!(ch, '=' | ':');
        if matches!(ch, '\\' | '"' | '$' | '`') {
            double.push('\\');
        }
        double.push(ch);

        // Both xtrace and %q use ANSI-C quoting for control characters.
        if ch.is_ascii_control() {
            control(&mut ansi, ch, true);
        } else {
            if matches!(ch, '\\' | '\'') {
                ansi.push('\\');
            }
            ansi.push(ch);
        }
    }
    // The value may also follow a prefix in the same argument.
    if value.starts_with(['#', '~']) && word[1..] != *value {
        add(word[1..].to_owned());
    }
    if word != value {
        add(word);
    }
    if double != value {
        add(double);
    }
    // A shell running in the C locale writes non-ASCII UTF-8 bytes
    // using three octal digits each, inside the same ANSI-C quotes.
    if !ansi.is_ascii() {
        add(adjacent_quotes(value, true));
        let mut bytes = String::new();
        for byte in ansi.bytes() {
            if byte.is_ascii() {
                bytes.push(char::from(byte));
            } else {
                octal(&mut bytes, byte);
            }
        }
        add(bytes);
    }
    if ansi != value {
        if value.contains('\u{1b}') {
            add(ansi.replace(r"\E", r"\e"));
        }
        add(ansi);
    }
}

/// GNU printf %q closes its single quotes for each run of controls,
/// then resumes ordinary quoting. Leave the two outer quotes in place.
fn adjacent_quotes(value: &str, ascii_only: bool) -> String {
    let mut body = String::new();
    let mut controls = false;
    for ch in value.chars() {
        if ch.is_ascii_control() || (ascii_only && !ch.is_ascii()) {
            if !controls {
                body.push_str("'$'");
            }
            if ch.is_ascii() {
                control(&mut body, ch, false);
            } else {
                for byte in ch.encode_utf8(&mut [0; 4]).bytes() {
                    octal(&mut body, byte);
                }
            }
            controls = true;
        } else {
            if ch == '\'' {
                body.push_str(r"'\''");
            } else {
                if controls {
                    body.push_str("''");
                }
                body.push(ch);
            }
            controls = false;
        }
    }
    body
}

fn control(out: &mut String, ch: char, bash: bool) {
    match ch {
        '\u{7}' => out.push_str(r"\a"),
        '\u{8}' => out.push_str(r"\b"),
        '\t' => out.push_str(r"\t"),
        '\n' => out.push_str(r"\n"),
        '\u{b}' => out.push_str(r"\v"),
        '\u{c}' => out.push_str(r"\f"),
        '\r' => out.push_str(r"\r"),
        '\u{1b}' if bash => out.push_str(r"\E"),
        _ => octal(out, ch as u8),
    }
}

fn octal(out: &mut String, byte: u8) {
    use std::fmt::Write;
    write!(out, "\\{byte:03o}").expect("write to string");
}

/// Backslash quoting within a printable Bash word.
pub(super) fn word_escape(ch: char, after_assignment: bool) -> bool {
    " !\"$&'()*,;<>?[\\]^".contains(ch)
        || matches!(ch, '{' | '|' | '}' | '`')
        || (ch == '~' && after_assignment)
}
