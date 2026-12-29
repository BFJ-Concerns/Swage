/*!
What a search is held to where whoever runs it says what it may open.
*/

use std::{
    path::{Path, PathBuf},
    sync::OnceLock,
};

use crate::flags::{InputSource, LowArgs, Mode, PatternSource};

type Allows = Box<dyn Fn(&Path) -> bool + Send + Sync>;

struct Held {
    lists: Allows,
    reads: Allows,
}

static HELD: OnceLock<Held> = OnceLock::new();

pub(crate) fn hold(lists: Allows, reads: Allows) {
    let _ = HELD.set(Held { lists, reads });
}

impl Held {
    fn allows(&self, mode: Mode, path: &Path) -> bool {
        match mode {
            Mode::Files => (self.lists)(path),
            _ => (self.reads)(path),
        }
    }
}

fn refused(path: &Path, mode: Mode) -> anyhow::Error {
    let open = if matches!(mode, Mode::Files) { "list" } else { "read" };
    anyhow::anyhow!("{}: this command may not {open} it", path.display())
}

/// Refuse what starts another program, and the files a flag names that may
/// not be read.
pub(crate) fn allow(low: &LowArgs) -> anyhow::Result<()> {
    let Some(held) = HELD.get() else { return Ok(()) };
    let starts_a_program = [
        (low.pre.is_some(), "--pre"),
        (low.hostname_bin.is_some(), "--hostname-bin"),
        (low.search_zip, "--search-zip"),
    ];
    if let Some((_, flag)) = starts_a_program.iter().find(|(given, _)| *given)
    {
        anyhow::bail!(
            "{flag} is not available: this command starts no other program"
        );
    }
    let patterns = low.patterns.iter().filter_map(|source| match source {
        PatternSource::File(path) => Some(path),
        PatternSource::Regexp(_) => None,
    });
    let inputs = low.inputs.iter().filter_map(|source| match source {
        InputSource::LineTerminated(path)
        | InputSource::NulTerminated(path) => Some(path),
        InputSource::PositionalArgument(_) => None,
    });
    for path in patterns.chain(inputs).chain(&low.ignore_file) {
        if path != Path::new("-") && path.exists() && !(held.reads)(path) {
            return Err(refused(path, Mode::default()));
        }
    }
    Ok(())
}

/// Keep a walk over `paths` to what may be opened.
pub(crate) fn walk(
    builder: &mut ignore::WalkBuilder,
    paths: &[PathBuf],
    mode: Mode,
) -> anyhow::Result<()> {
    let Some(held) = HELD.get() else { return Ok(()) };
    for path in paths {
        if path != Path::new("-") && path.exists() && !held.allows(mode, path)
        {
            return Err(refused(path, mode));
        }
    }
    builder.filter_entry(move |entry| {
        entry.is_stdin() || held.allows(mode, entry.path())
    });
    Ok(())
}
