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
    types::Types,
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

/// Ignore and filter settings carried into a held walk so only readable
/// ignore files influence results or diagnostics, while matching `ignore`'s
/// precedence, repository boundaries and hidden-file whitelisting.
pub(crate) struct WalkOptions {
    pub(crate) cwd: PathBuf,
    pub(crate) hidden: bool,
    pub(crate) dot: bool,
    pub(crate) vcs: bool,
    pub(crate) global: bool,
    pub(crate) exclude: bool,
    pub(crate) parents: bool,
    pub(crate) require_git: bool,
    pub(crate) case_insensitive: bool,
    pub(crate) globs: Override,
    pub(crate) types: Types,
    pub(crate) ignore_files: Vec<PathBuf>,
}

/// Keep a walk over `paths` to what may be opened, and apply overrides,
/// readable ignore files, types and hidden-file filtering in `ignore`'s order.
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
    let cwd = absolute_clean(&options.cwd, &options.cwd);
    let roots = paths
        .iter()
        .filter(|path| *path != Path::new("-"))
        .map(|path| absolute_clean(&cwd, path))
        .collect();
    let ignores = ReadableIgnores::new(held, cwd, options, roots);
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
        if entry.depth() == 0 {
            return true;
        }
        ignores.should_include(held, entry, is_dir)
    });
    Ok(())
}

struct DirIgnores {
    parent: Option<Arc<DirIgnores>>,
    under_root: bool,
    has_git: bool,
    rgignore: Option<Gitignore>,
    ignore: Option<Gitignore>,
    gitignore: Option<Gitignore>,
    git_exclude: Option<Gitignore>,
}

struct ReadableIgnores {
    cwd: PathBuf,
    options: WalkOptions,
    roots: Vec<PathBuf>,
    git_global: Option<Gitignore>,
    explicit_ignores: Vec<Gitignore>,
    cache: Mutex<HashMap<PathBuf, Arc<DirIgnores>>>,
}

impl ReadableIgnores {
    fn new(
        held: &Held,
        cwd: PathBuf,
        options: WalkOptions,
        roots: Vec<PathBuf>,
    ) -> Self {
        let git_global = if options.global {
            readable_gitconfig_excludes_path(held, &cwd).and_then(|path| {
                let abs = absolute_clean(&cwd, &path);
                load_ignore(held, &cwd, &abs, options.case_insensitive)
            })
        } else {
            None
        };
        let mut explicit_ignores = Vec::new();
        for path in &options.ignore_files {
            if path.exists() && !(held.reads)(path) {
                continue;
            }
            let mut builder = GitignoreBuilder::new(&cwd);
            if let Some(err) = builder.add(path) {
                ignore_message!("{}", crate::messages::stderr_error(err));
            }
            match builder.build() {
                Ok(gi) if !gi.is_empty() => explicit_ignores.push(gi),
                Ok(_) => {}
                Err(err) => {
                    ignore_message!("{}", crate::messages::stderr_error(err));
                }
            }
        }
        Self {
            cwd,
            options,
            roots,
            git_global,
            explicit_ignores,
            cache: Mutex::new(HashMap::new()),
        }
    }

    fn has_any_ignore_rules(&self) -> bool {
        self.options.dot
            || self.options.vcs
            || self.options.exclude
            || self.options.global
            || !self.explicit_ignores.is_empty()
    }

    fn should_include(
        &self,
        held: &Held,
        entry: &ignore::DirEntry,
        is_dir: bool,
    ) -> bool {
        let raw = entry.path();
        let stripped = raw.strip_prefix("./").unwrap_or(raw);
        if !self.options.globs.is_empty() {
            match self.options.globs.matched(stripped, is_dir) {
                Match::Whitelist(_) => return true,
                Match::Ignore(_) => return false,
                Match::None => {}
            }
        }
        let mut whitelisted = false;
        if self.has_any_ignore_rules() {
            match self.matched_ignore(held, raw, is_dir) {
                Match::Ignore(()) => return false,
                Match::Whitelist(()) => whitelisted = true,
                Match::None => {}
            }
        }
        if !self.options.types.is_empty() {
            match self.options.types.matched(stripped, is_dir) {
                Match::Ignore(_) => return false,
                Match::Whitelist(_) => whitelisted = true,
                Match::None => {}
            }
        }
        if !whitelisted && self.options.hidden && is_hidden_entry(entry) {
            return false;
        }
        true
    }

    fn matched_ignore(
        &self,
        held: &Held,
        path: &Path,
        is_dir: bool,
    ) -> Match<()> {
        let abs = absolute_clean(&self.cwd, path);
        let Some(parent) = abs.parent() else {
            return Match::None;
        };
        let rules = self.for_dir(held, parent);

        let any_git = !self.options.require_git
            || iter_chain(rules.as_ref()).any(|dir| dir.has_git);
        let mut saw_git = false;
        let (
            mut m_custom_ignore,
            mut m_ignore,
            mut m_gi,
            mut m_gi_exclude,
            mut m_explicit,
        ) = (Match::None, Match::None, Match::None, Match::None, Match::None);

        for dir in iter_chain(rules.as_ref()) {
            let apply_rules = dir.under_root || self.options.parents;
            if apply_rules {
                if m_custom_ignore.is_none()
                    && let Some(matcher) = dir.rgignore.as_ref()
                {
                    m_custom_ignore =
                        matcher.matched(&abs, is_dir).map(|_| ());
                }
                if m_ignore.is_none()
                    && let Some(matcher) = dir.ignore.as_ref()
                {
                    m_ignore = matcher.matched(&abs, is_dir).map(|_| ());
                }
                if any_git
                    && !saw_git
                    && m_gi.is_none()
                    && let Some(matcher) = dir.gitignore.as_ref()
                {
                    m_gi = matcher.matched(&abs, is_dir).map(|_| ());
                }
                if any_git
                    && !saw_git
                    && m_gi_exclude.is_none()
                    && let Some(matcher) = dir.git_exclude.as_ref()
                {
                    m_gi_exclude = matcher.matched(&abs, is_dir).map(|_| ());
                }
            }
            saw_git = saw_git || dir.has_git;
        }
        for gi in self.explicit_ignores.iter().rev() {
            if !m_explicit.is_none() {
                break;
            }
            m_explicit = gi.matched(&abs, is_dir).map(|_| ());
        }
        let m_global = if any_git {
            self.git_global
                .as_ref()
                .map_or(Match::None, |gi| gi.matched(&abs, is_dir).map(|_| ()))
        } else {
            Match::None
        };

        m_custom_ignore
            .or(m_ignore)
            .or(m_gi)
            .or(m_gi_exclude)
            .or(m_global)
            .or(m_explicit)
    }

    fn for_dir(&self, held: &Held, dir: &Path) -> Arc<DirIgnores> {
        if let Some(cached) = self.cache.lock().unwrap().get(dir) {
            return Arc::clone(cached);
        }
        let under_root = self.roots.iter().any(|root| dir.starts_with(root));
        let parent = dir.parent().map(|parent| self.for_dir(held, parent));

        let check_vcs_dir = self.options.require_git
            && (self.options.vcs || self.options.exclude);
        let has_git = check_vcs_dir
            && (held.lists)(dir)
            && (dir.join(".git").exists() || dir.join(".jj").exists());

        let load_rules = under_root || self.options.parents;
        let ci = self.options.case_insensitive;
        let rgignore = if load_rules && self.options.dot {
            load_ignore(held, dir, &dir.join(".rgignore"), ci)
        } else {
            None
        };
        let ignore = if load_rules && self.options.dot {
            load_ignore(held, dir, &dir.join(".ignore"), ci)
        } else {
            None
        };
        let gitignore = if load_rules && self.options.vcs {
            load_ignore(held, dir, &dir.join(".gitignore"), ci)
        } else {
            None
        };
        let git_exclude = if load_rules && self.options.exclude {
            readable_git_exclude(held, dir)
                .and_then(|exclude| load_ignore(held, dir, &exclude, ci))
        } else {
            None
        };

        let built = Arc::new(DirIgnores {
            parent,
            under_root,
            has_git,
            rgignore,
            ignore,
            gitignore,
            git_exclude,
        });
        let mut cache = self.cache.lock().unwrap();
        Arc::clone(cache.entry(dir.to_path_buf()).or_insert_with(|| built))
    }
}

fn iter_chain(start: &DirIgnores) -> impl Iterator<Item = &DirIgnores> {
    std::iter::successors(Some(start), |dir| dir.parent.as_deref())
}

fn is_hidden_entry(entry: &ignore::DirEntry) -> bool {
    let path = entry.path();
    #[cfg(unix)]
    let name = {
        use std::os::unix::ffi::OsStrExt;

        let bytes = path.as_os_str().as_bytes();
        let start =
            bytes.iter().rposition(|&b| b == b'/').map_or(0, |i| i + 1);
        let name = &bytes[start..];
        if name.is_empty() || name == b"." || name == b".." {
            None
        } else {
            Some(name)
        }
    };
    #[cfg(not(unix))]
    let name = path.file_name().map(|n| n.as_encoded_bytes());
    name.is_some_and(|n| n.starts_with(b"."))
}

fn load_ignore(
    held: &Held,
    root: &Path,
    file: &Path,
    case_insensitive: bool,
) -> Option<Gitignore> {
    if !(held.reads)(file) || !file.is_file() {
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

fn readable_gitconfig_excludes_path(
    held: &Held,
    cwd: &Path,
) -> Option<PathBuf> {
    let read_excludes = |path: PathBuf| {
        let abs = absolute_clean(cwd, &path);
        if !(held.reads)(&abs) {
            return None;
        }
        let bytes = std::fs::read(&abs).ok()?;
        parse_excludes_file(&bytes)
    };
    let global_env = std::env::var_os("GIT_CONFIG_GLOBAL")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .and_then(read_excludes);
    let system_path = std::env::var_os("GIT_CONFIG_SYSTEM")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/etc/gitconfig"));

    global_env
        .or_else(|| {
            home_dir().map(|h| h.join(".gitconfig")).and_then(read_excludes)
        })
        .or_else(|| {
            xdg_config_root()
                .map(|x| x.join("git/config"))
                .and_then(read_excludes)
        })
        .or_else(|| read_excludes(system_path))
        .or_else(|| xdg_config_root().map(|x| x.join("git/ignore")))
}

fn xdg_config_root() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|h| h.join(".config")))
}

fn home_dir() -> Option<PathBuf> {
    #[allow(deprecated)]
    std::env::home_dir()
}

fn parse_excludes_file(data: &[u8]) -> Option<PathBuf> {
    for raw in data.split(|&b| b == b'\n') {
        let Ok(line) = std::str::from_utf8(raw) else {
            continue;
        };
        let Some((key, value)) = line.trim().split_once('=') else {
            continue;
        };
        if !key.trim().eq_ignore_ascii_case("excludesfile") {
            continue;
        }
        let mut value = value.trim();
        if let Some(rest) = value.strip_prefix('"') {
            value = rest.trim_start();
        }
        if let Some(rest) = value.strip_suffix('"') {
            value = rest.trim_end();
        }
        if !value.is_empty() && !value.chars().any(char::is_whitespace) {
            return Some(PathBuf::from(expand_tilde(value)));
        }
    }
    None
}

fn expand_tilde(path: &str) -> String {
    let Some(rest) = path.strip_prefix('~') else {
        return path.to_owned();
    };
    if !rest.is_empty() && !rest.starts_with(std::path::is_separator) {
        return path.to_owned();
    }
    let Some(home) = home_dir() else {
        return path.to_owned();
    };
    format!("{}{rest}", home.to_string_lossy())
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
    let common = if (held.reads)(&commondir_file) && commondir_file.is_file() {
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
