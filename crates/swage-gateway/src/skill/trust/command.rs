//! Recognise a single invocation. Anything needing shell evaluation goes
//! through the ordinary shell review, including pipelines and substitutions.

use std::path::{Component, Path, PathBuf};

pub(super) struct Script {
    words: Vec<String>,
    index: usize,
}

impl Script {
    pub(super) fn parse(command: &str) -> Option<Self> {
        let words = literal_words(command)?;
        let first = words.first()?;
        // A bare interpreter name stays bare. The command's environment
        // resolves it, as it does for a script's own `env` line and for
        // the same command under shell review.
        let interpreter = first
            .strip_prefix("/usr/bin/")
            .or_else(|| first.strip_prefix("/bin/"))
            .unwrap_or(first);
        let index = match interpreter {
            "sh" | "bash" | "python" | "python3" | "node" | "ruby" | "perl" => 1,
            _ => 0,
        };
        let path = Path::new(words.get(index)?);
        if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
            return None;
        }
        Some(Self { words, index })
    }

    pub(super) fn path(&self) -> &Path {
        Path::new(&self.words[self.index])
    }

    pub(super) fn relative_to(&self, directory: &Path) -> Option<PathBuf> {
        let relative = self.path().strip_prefix(directory).ok()?;
        // An interpreter may read other file formats as code. Keep data
        // files outside the scripts folder out of that grant.
        if self.index != 0
            && !relative.starts_with("scripts")
            && !matches!(
                relative.extension()?.to_str()?,
                "sh" | "bash" | "py" | "js" | "mjs" | "cjs" | "rb" | "pl"
            )
        {
            return None;
        }
        Some(relative.to_owned())
    }

    /// Rebuild the shell source solely from literal arguments, including
    /// the host-chosen path to the reviewed copy.
    pub(super) fn pinned(mut self, path: &Path) -> Option<String> {
        self.words[self.index] = path.to_str()?.to_owned();
        Some(
            self.words
                .iter()
                .map(|word| format!("'{}'", word.replace('\'', "'\\''")))
                .collect::<Vec<_>>()
                .join(" "),
        )
    }
}

fn literal_words(command: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut chars = command.chars().peekable();
    while let Some(ch) = chars.next() {
        let mut word = String::new();
        match ch {
            ' ' | '\t' => continue,
            '\'' | '"' => loop {
                let c = chars.next()?;
                if c == ch {
                    break;
                }
                if c.is_control() || (ch == '"' && matches!(c, '$' | '`' | '\\')) {
                    return None;
                }
                word.push(c);
            },
            _ => {
                word.push(ch);
                while let Some(c) = chars.next_if(|c| !matches!(c, ' ' | '\t')) {
                    word.push(c);
                }
                if !word
                    .chars()
                    .all(|c| c.is_alphanumeric() || "-_./=:+,@%".contains(c))
                {
                    return None;
                }
            }
        }
        if chars.peek().is_some_and(|c| !matches!(c, ' ' | '\t')) {
            return None;
        }
        words.push(word);
    }
    Some(words)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_script_keeps_literal_arguments_and_uses_the_reviewed_path() {
        let script = Script::parse("python3 '/demo/scripts/run me.py' \"a'b\" --verbose").unwrap();
        assert_eq!(script.path(), Path::new("/demo/scripts/run me.py"));
        assert_eq!(
            script.pinned(Path::new("/a b/c.py")).unwrap(),
            "'python3' '/a b/c.py' 'a'\\''b' '--verbose'"
        );
        let named = Script::parse("/usr/bin/node /demo/scripts/run.mjs").unwrap();
        assert_eq!(
            named.pinned(Path::new("/copy/run.mjs")).unwrap(),
            "'/usr/bin/node' '/copy/run.mjs'"
        );
    }

    #[test]
    fn shell_source_and_interpreter_options_need_normal_review() {
        for command in [
            "/demo/a.sh && echo x",
            "/demo/a.sh;echo x",
            "/demo/a.sh\necho x",
            "/demo/a.sh | cat",
            "/demo/a.sh >out",
            "/demo/a.sh $(whoami)",
            "/demo/a.sh \"$HOME\"",
            "/demo/a.sh `id`",
            "/demo/a.sh *",
            "sh -c /demo/a.sh",
            "python3 -m /demo/a.py",
            "bash /demo/../other",
            "FOO=1 /demo/a.sh",
            "sh '/demo/a.sh",
            "sh '/demo/a.sh'foo",
            "scripts/a.sh",
            "cat /demo/a.sh",
        ] {
            assert!(Script::parse(command).is_none(), "{command}");
        }
    }
}
