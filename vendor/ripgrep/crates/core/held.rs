/*!
What a search is held to where whoever runs it says what it may open.
*/

use std::{
    collections::HashMap,
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};

use ignore::{
    Match,
    gitignore::{Gitignore, GitignoreBuilder},
    overrides::Override,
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

pub(crate) fn is_active() -> bool {
    HELD.get().is_some()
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

/// Ignore settings carried into a held walk so only readable ignore files
/// influence results or diagnostics.
pub(crate) struct WalkOptions {
    pub(crate) cwd: PathBuf,
    pub(crate) dot: bool,
    pub(crate) vcs: bool,
    pub(crate) exclude: bool,
    pub(crate) parents: bool,
    pub(crate) require_git: bool,
    pub(crate) case_insensitive: bool,
    pub(crate) globs: Override,
}

/// Keep a walk over `paths` to what may be opened, and apply only automatic
/// ignore files that `held.reads` permits.
pub(crate) fn walk(
    builder: &mut ignore::WalkBuilder,
    paths: &[PathBuf],
    mode: Mode,
    options: WalkOptions,
) -> anyhow::Result<()> {
    let Some(held) = HELD.get() else { return Ok(()) };
    for path in paths {
        if path != Path::new("-") && path.exists() && !held.allows(mode, path)
        {
            return Err(refused(path, mode));
        }
    }
    let roots = paths
        .iter()
        .filter(|path| *path != Path::new("-"))
        .map(|path| absolute_clean(&options.cwd, path))
        .collect();
    let ignores = ReadableIgnores::new(options, roots);
    builder.filter_entry(move |entry| {
        if entry.is_stdin() {
            return true;
        }
        let is_dir = entry.file_type().is_some_and(|ft| ft.is_dir());
        let allowed = match mode {
            Mode::Files => (held.lists)(entry.path()),
            _ if is_dir => (held.lists)(entry.path()),
            _ => (held.reads)(entry.path()),
        };
        if !allowed {
            return false;
        }
        if entry.depth() == 0 || !ignores.enabled() {
            return true;
        }
        match ignores.options.globs.matched(entry.path(), is_dir) {
            Match::Whitelist(_) => return true,
            Match::Ignore(_) => return false,
            Match::None => {}
        }
        !ignores.is_ignored(held, entry.path(), is_dir)
    });
    Ok(())
}

struct DirIgnores {
    parent: Option<Arc<DirIgnores>>,
    in_git: bool,
    rgignore: Option<Gitignore>,
    ignore: Option<Gitignore>,
    gitignore: Option<Gitignore>,
    git_exclude: Option<Gitignore>,
}

struct ReadableIgnores {
    options: WalkOptions,
    roots: Vec<PathBuf>,
    cache: Mutex<HashMap<PathBuf, Arc<DirIgnores>>>,
}

impl ReadableIgnores {
    fn new(options: WalkOptions, roots: Vec<PathBuf>) -> Self {
        Self { options, roots, cache: Mutex::new(HashMap::new()) }
    }

    fn enabled(&self) -> bool {
        self.options.dot || self.options.vcs
    }

    fn is_ignored(&self, held: &Held, path: &Path, is_dir: bool) -> bool {
        let abs = absolute_clean(&self.options.cwd, path);
        let Some(parent) = abs.parent() else { return false };
        let rules = self.for_dir(held, parent);
        let mut current = Some(rules.as_ref());
        while let Some(dir) = current {
            for matcher in [
                dir.rgignore.as_ref(),
                dir.ignore.as_ref(),
                dir.gitignore.as_ref(),
                dir.git_exclude.as_ref(),
            ]
            .into_iter()
            .flatten()
            {
                match matcher.matched(&abs, is_dir) {
                    Match::Whitelist(_) => return false,
                    Match::Ignore(_) => return true,
                    Match::None => {}
                }
            }
            current = dir.parent.as_deref();
        }
        false
    }

    fn for_dir(&self, held: &Held, dir: &Path) -> Arc<DirIgnores> {
        if let Some(cached) = self.cache.lock().unwrap().get(dir) {
            return Arc::clone(cached);
        }
        let parent = dir.parent().and_then(|parent| {
            let under_root =
                self.roots.iter().any(|root| parent.starts_with(root));
            if under_root || (self.options.parents && (held.reads)(parent)) {
                Some(self.for_dir(held, parent))
            } else {
                None
            }
        });
        let parent_in_git = parent.as_ref().is_some_and(|p| p.in_git);
        let has_vcs_marker = (held.lists)(dir)
            && (dir.join(".git").exists() || dir.join(".jj").exists());
        let in_git = parent_in_git || has_vcs_marker;

        let ci = self.options.case_insensitive;
        let rgignore = if self.options.dot {
            load_ignore(held, dir, &dir.join(".rgignore"), ci)
        } else {
            None
        };
        let ignore = if self.options.dot {
            load_ignore(held, dir, &dir.join(".ignore"), ci)
        } else {
            None
        };
        let gitignore =
            if self.options.vcs && (!self.options.require_git || in_git) {
                load_ignore(held, dir, &dir.join(".gitignore"), ci)
            } else {
                None
            };
        let git_exclude = if self.options.exclude {
            readable_git_exclude(held, dir)
                .and_then(|exclude| load_ignore(held, dir, &exclude, ci))
        } else {
            None
        };

        let built = Arc::new(DirIgnores {
            parent,
            in_git,
            rgignore,
            ignore,
            gitignore,
            git_exclude,
        });
        let mut cache = self.cache.lock().unwrap();
        Arc::clone(cache.entry(dir.to_path_buf()).or_insert_with(|| built))
    }
}

fn load_ignore(
    held: &Held,
    root: &Path,
    file: &Path,
    case_insensitive: bool,
) -> Option<Gitignore> {
    if !file.is_file() || !(held.reads)(file) {
        return None;
    }
    let mut builder = GitignoreBuilder::new(root);
    if let Err(err) = builder.case_insensitive(case_insensitive) {
        ignore_message!("{}", crate::messages::stderr_error(err));
        return None;
    }
    if let Some(err) = builder.add(file) {
        ignore_message!("{}", crate::messages::stderr_error(err));
    }
    match builder.build() {
        Ok(gi) if !gi.is_empty() => Some(gi),
        Ok(_) => None,
        Err(err) => {
            ignore_message!("{}", crate::messages::stderr_error(err));
            None
        }
    }
}

fn readable_git_exclude(held: &Held, dir: &Path) -> Option<PathBuf> {
    let dot_git = dir.join(".git");
    if !(held.lists)(dir) {
        return None;
    }
    let metadata = std::fs::metadata(&dot_git).ok()?;
    let git_dir = if metadata.is_dir() {
        dot_git
    } else if metadata.is_file() && (held.reads)(&dot_git) {
        let content = std::fs::read_to_string(&dot_git).ok()?;
        let line = content.lines().next()?;
        let target = line.strip_prefix("gitdir:")?.trim();
        let target_path = Path::new(target);
        if target_path.is_absolute() {
            target_path.to_path_buf()
        } else {
            dir.join(target_path)
        }
    } else {
        return None;
    };
    let commondir_file = git_dir.join("commondir");
    let common = if commondir_file.is_file() && (held.reads)(&commondir_file) {
        let rel = std::fs::read_to_string(&commondir_file).ok()?;
        let rel = rel.trim();
        let rel_path = Path::new(rel);
        if rel_path.is_absolute() {
            rel_path.to_path_buf()
        } else {
            git_dir.join(rel_path)
        }
    } else {
        git_dir
    };
    Some(common.join("info/exclude"))
}

fn absolute_clean(cwd: &Path, path: &Path) -> PathBuf {
    let joined =
        if path.is_absolute() { path.to_path_buf() } else { cwd.join(path) };
    let mut cleaned = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                cleaned.pop();
            }
            other => cleaned.push(other),
        }
    }
    cleaned
}
