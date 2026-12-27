/// Match the bodies of quoted words, leaving the surrounding quotes and
/// command intact. Generate the spellings from the registered value. Never
/// interpret unrelated prose as shell syntax or execute an expansion.
pub(super) fn spellings(value: &str, mut add: impl FnMut(String)) {
    if value.contains('\'') {
        add(value.replace('\'', r"'\''"));
        add(value.replace('\'', r#"'"'"'"#));
    }
    let mut word = String::new();
    let mut double = String::new();
    let mut ansi = String::new();
    let mut after_assignment = false;
    for (index, ch) in value.char_indices() {
        // Bash printf %q uses a backslash for shell metacharacters in
        // printable words. Tilde and comment expansion depend on position.
        if " !\"$&'()*,;<>?[\\]^".contains(ch)
            || matches!(ch, '{' | '|' | '}' | '`')
            || (ch == '#' && index == 0)
            || (ch == '~' && (index == 0 || after_assignment))
        {
            word.push('\\');
        }
        word.push(ch);
        after_assignment = matches!(ch, '=' | ':');
        if matches!(ch, '\\' | '"' | '$' | '`') {
            double.push('\\');
        }
        double.push(ch);

        // Both xtrace and %q use ANSI-C quoting for control characters.
        match ch {
            '\u{7}' => ansi.push_str(r"\a"),
            '\u{8}' => ansi.push_str(r"\b"),
            '\t' => ansi.push_str(r"\t"),
            '\n' => ansi.push_str(r"\n"),
            '\u{b}' => ansi.push_str(r"\v"),
            '\u{c}' => ansi.push_str(r"\f"),
            '\r' => ansi.push_str(r"\r"),
            '\u{1b}' => ansi.push_str(r"\E"),
            '\\' | '\'' => {
                ansi.push('\\');
                ansi.push(ch);
            }
            ch if ch.is_ascii_control() => {
                use std::fmt::Write;
                write!(ansi, "\\{:03o}", ch as u8).expect("write to string");
            }
            ch => ansi.push(ch),
        }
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
        use std::fmt::Write;
        let mut bytes = String::new();
        for byte in ansi.bytes() {
            if byte.is_ascii() {
                bytes.push(char::from(byte));
            } else {
                write!(bytes, "\\{byte:03o}").expect("write to string");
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
