//! What runs in place of a shell where the kernel cannot hold one to looking:
//! one command, which Swage's own binary carries out and which keeps itself to
//! the files it was given.
//!
//! It is a search with ripgrep, a listing, or a stretch of a file, so that an
//! agent there can find a file or folder, search inside files and read on in
//! a result too long to return.

use std::ffi::OsString;
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::Parser;
use swage_core::SandboxError;
use swage_sandbox::{HeldProgram, LookOnly, held_program};
use tokio::process::Command;

use crate::programs::{SEARCH, started_as};

const LIST: &str = "ls";
const READ: &str = "tail";

/// A command that needs no shell.
pub(super) enum LoneCommand {
    /// ripgrep, with its arguments.
    Search(Vec<String>),
    /// A listing, with the arguments of [`Listing`].
    List(Vec<String>),
    Read(Stretch),
}

impl LoneCommand {
    /// `command`, where it is one of these. What `sh` would do with it beyond
    /// splitting it into words is refused, since no `sh` runs it.
    pub(super) fn parse(command: &str) -> Result<Self, String> {
        if let Some(stretch) = Stretch::parse(command) {
            return Ok(Self::Read(stretch));
        }
        let mut words = words(command)?;
        let program = (!words.is_empty()).then(|| words.remove(0));
        match program.as_deref() {
            Some(SEARCH) => Ok(Self::Search(words)),
            Some(LIST) => Ok(Self::List(words)),
            _ => Err(format!("{ONLY}.")),
        }
    }

    /// The process that carries it out and opens only what `look` does.
    pub(super) fn held_to(&self, look: &LookOnly) -> Result<Command, SandboxError> {
        match self {
            Self::Search(args) => held_program(look, SEARCH, args),
            Self::List(args) => held_program(look, LIST, args),
            Self::Read(stretch) => held_program(
                look,
                READ,
                &[
                    stretch.path.clone(),
                    stretch.from.to_string(),
                    stretch.length.to_string(),
                ],
            ),
        }
    }
}

const ONLY: &str = "This system cannot hold a command to looking, so what runs here is one \
    `rg` or `ls` command by itself";

/// The words of `command`, which mean the same to a shell as they say.
fn words(command: &str) -> Result<Vec<String>, String> {
    let mut quote = None;
    let mut characters = command.trim().chars().peekable();
    while let Some(character) = characters.next() {
        match (quote, character) {
            (Some(open), _) if character == open => quote = None,
            (None, '\'' | '"') => quote = Some(character),
            (None | Some('"'), '\\') => {
                characters.next();
            }
            (None, '|' | '&' | ';' | '<' | '>' | '(' | ')' | '\n') => {
                return Err(format!(
                    "{ONLY}, without pipes, redirections or a second command."
                ));
            }
            (None, '*' | '?' | '[' | '~') => {
                return Err(format!(
                    "{ONLY}, and no shell expands `{character}`. Put a pattern in quotes, \
                     choose files with `rg -g`, and write paths out."
                ));
            }
            (None | Some('"'), '`') => {
                return Err(format!("{ONLY}, and no shell runs what is in backquotes."));
            }
            (None | Some('"'), '$')
                if characters
                    .peek()
                    .is_some_and(|next| next.is_alphanumeric() || "_{(".contains(*next)) =>
            {
                return Err(format!(
                    "{ONLY}, and no shell expands `$`. Put a pattern that has one in single \
                     quotes."
                ));
            }
            _ => {}
        }
    }
    shlex::split(command).ok_or_else(|| "The command has a quote that is not closed.".to_owned())
}

/// `length` bytes of the file at `path`, after the first `from` of them.
pub(super) struct Stretch {
    pub path: String,
    pub from: u64,
    pub length: u64,
}

impl Stretch {
    /// The command that reads it, in any shell and as a [`LoneCommand`]: who
    /// writes it cannot tell which the machine that runs it has.
    pub(super) fn command(&self) -> Option<String> {
        let path = shlex::try_quote(&self.path).ok()?;
        let (start, length) = (self.from.checked_add(1)?, self.length);
        Some(format!("{READ} -c +{start} -- {path} | head -c {length}"))
    }

    /// Recognise the exact command emitted for saved output. Leave other
    /// commands, including ordinary byte slices of workspace files, alone.
    /// The actual machine may have a smaller limit. Read around both ends
    /// under the same confinement as the command itself.
    pub(super) fn saved_page(command: &str, cap: usize) -> Option<SavedPage> {
        use super::cut_edges::AROUND;
        let stretch = Self::parse(command)?;
        if stretch.command()? != command || !is_saved_output(&stretch.path) {
            return None;
        }
        let limit = cap.min(usize::try_from(stretch.length).ok()?);
        if limit == 0 {
            return None;
        }
        let offset = usize::try_from(stretch.from).ok()?;
        let before = offset.min(AROUND);
        let wanted = super::file_read::window_size(limit, before);
        offset.checked_add(wanted)?;
        let command = Self {
            path: stretch.path.clone(),
            from: (offset - before) as u64,
            length: wanted as u64,
        }
        .command()?;
        Some(SavedPage {
            command,
            path: stretch.path,
            offset,
            limit,
            wanted,
        })
    }

    fn parse(command: &str) -> Option<Self> {
        let (read, length) = command.rsplit_once("| head -c ")?;
        let [program, count, start, end_of_options, path] =
            <[String; 5]>::try_from(words(read).ok()?).ok()?;
        if [program, count, end_of_options] != [READ, "-c", "--"] {
            return None;
        }
        let start: u64 = start.strip_prefix('+')?.parse().ok()?;
        Some(Self {
            path,
            from: start.saturating_sub(1),
            length: length.trim().parse().ok()?,
        })
    }
}

/// Only for identifying an offered continuation. Actual access is
/// determined by the confined command on the executing machine.
pub(super) fn is_saved_output(path: &str) -> bool {
    Path::new(path)
        .ancestors()
        .any(|p| p.ends_with(swage_tool::context::TOOL_OUTPUT_ROOT))
}

pub(super) struct SavedPage {
    pub command: String,
    path: String,
    offset: usize,
    limit: usize,
    pub wanted: usize,
}

impl SavedPage {
    /// Only the requested bytes share the output budget with stderr.
    pub fn available(&self, bytes: &[u8]) -> usize {
        bytes
            .len()
            .saturating_sub(self.offset.min(super::cut_edges::AROUND))
            .min(self.limit)
    }

    pub fn result(&self, bytes: &[u8], limit: usize, interrupted: bool) -> serde_json::Value {
        let goes_on = interrupted || bytes.len() >= self.wanted;
        let bytes = if interrupted {
            swage_core::secret_masking::whole_characters(bytes)
        } else {
            bytes
        };
        super::file_read::page(
            super::file_read::Window {
                bytes,
                goes_on,
                stdout: true,
            },
            &self.path,
            self.offset,
            limit.min(self.limit),
            None,
            (!goes_on).then_some(
                (self.offset.saturating_sub(super::cut_edges::AROUND) + bytes.len()) as u64,
            ),
        )
    }
}

/// Carry out the command this process was started as, and open only what
/// `held` allows.
pub(crate) fn run(held: HeldProgram, args: &[OsString]) -> ExitCode {
    if started_as(args, SEARCH) {
        let reads = held.clone();
        return ripgrep::main_held(move |path| held.lists(path), move |path| reads.reads(path));
    }
    let mut out = BufWriter::new(io::stdout().lock());
    let ended = if started_as(args, LIST) {
        Listing::parse_from(args).write(&held, &mut out)
    } else {
        read_stretch(&held, &args[1..], &mut out)
    };
    match ended.and_then(|code| out.flush().map(|()| code)) {
        Ok(code) => ExitCode::from(code),
        // Whoever was reading has had enough.
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::from(2)
        }
    }
}

fn read_stretch(held: &HeldProgram, args: &[OsString], out: &mut impl Write) -> io::Result<u8> {
    let number = |index: usize| args.get(index)?.to_str()?.parse::<u64>().ok();
    let (Some(path), Some(from), Some(length)) = (args.first(), number(1), number(2)) else {
        return Err(io::Error::other("no stretch of a file was named"));
    };
    let path = Path::new(path);
    let read = || {
        if path.exists() && !held.reads(path) {
            return Err(io::Error::other("this command may not read it"));
        }
        let mut file = std::fs::File::open(path)?;
        file.seek(SeekFrom::Start(from))?;
        Ok(file.take(length))
    };
    match read() {
        Ok(mut stretch) => io::copy(&mut stretch, out).map(|_| 0),
        Err(error) => {
            eprintln!("{READ}: {}: {error}", path.display());
            Ok(1)
        }
    }
}

/// List files and folders, one to a line.
#[derive(Parser)]
#[command(name = LIST, disable_help_flag = true, args_override_self = true)]
struct Listing {
    /// Show names that start with a dot, `.` and `..` among them
    #[arg(short = 'a', long)]
    all: bool,
    /// Show names that start with a dot, without `.` and `..`
    #[arg(short = 'A', long)]
    almost_all: bool,
    /// Show the kind and permissions, size in bytes, time of the last change
    /// and where a link leads
    #[arg(short = 'l')]
    long: bool,
    /// One to a line, as it always is
    #[arg(short = '1')]
    one_to_a_line: bool,
    /// List the folders inside each folder too
    #[arg(short = 'R', long)]
    recursive: bool,
    /// Show a folder itself and not what is in it
    #[arg(short = 'd', long)]
    directory: bool,
    /// With -l, show sizes as 1.5K or 23M
    #[arg(short = 'h', long)]
    human_readable: bool,
    /// Mark a folder with `/`, a link with `@` and a program with `*`
    #[arg(short = 'F', long)]
    classify: bool,
    /// Mark a folder with `/`
    #[arg(short = 'p')]
    mark_folders: bool,
    /// The most recently changed first
    #[arg(short = 't')]
    by_time: bool,
    /// The largest first
    #[arg(short = 'S')]
    by_size: bool,
    /// Turn the order round
    #[arg(short = 'r', long)]
    reverse: bool,
    #[arg(long, action = clap::ArgAction::Help)]
    help: Option<bool>,
    /// The files and folders to list, or the working directory
    paths: Vec<PathBuf>,
}

/// One line of a listing.
struct Entry {
    name: OsString,
    path: PathBuf,
    /// Its own and not that of what it links to.
    metadata: std::fs::Metadata,
}

impl Entry {
    fn new(name: OsString, path: PathBuf) -> io::Result<Self> {
        let metadata = path.symlink_metadata()?;
        Ok(Self {
            name,
            path,
            metadata,
        })
    }
}

impl Listing {
    /// Write the listing, and give the code to exit with.
    fn write(mut self, held: &HeldProgram, out: &mut impl Write) -> io::Result<u8> {
        if self.paths.is_empty() {
            self.paths.push(PathBuf::from("."));
        }
        for path in &mut self.paths {
            if path.is_relative() && path.starts_with("~") {
                *path = Path::new(".").join(&*path);
            }
        }
        let mut code = 0;
        let (mut alone, mut folders) = (Vec::new(), Vec::new());
        for path in &self.paths {
            match self.is_folder_to_open(path) {
                Ok(true) => folders.push(path.clone()),
                Ok(false) => match named(held, path) {
                    Ok(entry) => alone.push(entry),
                    Err(error) => code = not_listed(path, &error, 2),
                },
                Err(error) => code = not_listed(path, &error, 2),
            }
        }
        let mut is_first = alone.is_empty();
        self.write_entries(&mut alone, out)?;

        let has_headings = self.recursive || self.paths.len() > 1;
        // The next to list is at the end.
        folders.sort_by(|one, other| other.cmp(one));
        while let Some(folder) = folders.pop() {
            let mut entries = match self.entries_of(held, &folder) {
                Ok(entries) => entries,
                Err(error) => {
                    let was_asked_for = self.paths.contains(&folder);
                    code = code.max(not_listed(&folder, &error, 1 + u8::from(was_asked_for)));
                    continue;
                }
            };
            if has_headings {
                if !is_first {
                    writeln!(out)?;
                }
                out.write_all(folder.as_os_str().as_bytes())?;
                writeln!(out, ":")?;
            }
            is_first = false;
            self.write_entries(&mut entries, out)?;
            if self.recursive {
                let inside = entries.into_iter().rev();
                folders.extend(
                    inside
                        .filter(|entry| entry.metadata.is_dir() && entry.name != ".")
                        .filter(|entry| entry.name != "..")
                        .map(|entry| entry.path),
                );
            }
        }
        Ok(code)
    }

    /// Whether what is in `path` is to be shown and not `path` itself. A link
    /// is shown itself by a long listing.
    fn is_folder_to_open(&self, path: &Path) -> io::Result<bool> {
        let itself = path.symlink_metadata()?;
        Ok(!self.directory
            && (itself.is_dir() || !self.long && itself.is_symlink() && path.is_dir()))
    }

    fn entries_of(&self, held: &HeldProgram, folder: &Path) -> io::Result<Vec<Entry>> {
        if !held.lists(folder) {
            return Err(refused());
        }
        let mut entries = Vec::new();
        if self.all {
            for name in [".", ".."] {
                entries.push(Entry::new(name.into(), folder.join(name))?);
            }
        }
        for entry in std::fs::read_dir(folder)? {
            let entry = entry?;
            let name = entry.file_name();
            if name.as_bytes().starts_with(b".") && !self.all && !self.almost_all {
                continue;
            }
            match Entry::new(name, entry.path()) {
                Ok(entry) => entries.push(entry),
                // It went as the folder was read.
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Ok(entries)
    }

    fn write_entries(&self, entries: &mut [Entry], out: &mut impl Write) -> io::Result<()> {
        entries.sort_by(|one, other| {
            let ahead = if self.by_size {
                other.metadata.len().cmp(&one.metadata.len())
            } else if self.by_time {
                let changed = |entry: &Entry| (entry.metadata.mtime(), entry.metadata.mtime_nsec());
                changed(other).cmp(&changed(one))
            } else {
                std::cmp::Ordering::Equal
            };
            ahead.then_with(|| one.name.cmp(&other.name))
        });
        if self.reverse {
            entries.reverse();
        }
        let sizes: Vec<_> = entries
            .iter()
            .map(|entry| self.size(entry.metadata.len()))
            .collect();
        let width = sizes.iter().map(String::len).max().unwrap_or(0);
        for (entry, size) in entries.iter().zip(sizes) {
            let (kind, mode) = (entry.metadata.file_type(), entry.metadata.mode());
            if self.long {
                let changed = chrono::DateTime::from_timestamp(entry.metadata.mtime(), 0)
                    .unwrap_or_default()
                    .with_timezone(&chrono::Local)
                    .format("%Y-%m-%d %H:%M");
                write!(out, "{} {size:>width$} {changed} ", permissions(mode))?;
            }
            out.write_all(entry.name.as_bytes())?;
            if kind.is_dir() && (self.classify || self.mark_folders) {
                write!(out, "/")?;
            } else if self.classify && kind.is_symlink() && !self.long {
                write!(out, "@")?;
            } else if self.classify && kind.is_file() && mode & 0o111 != 0 {
                write!(out, "*")?;
            }
            if self.long && kind.is_symlink() {
                write!(out, " -> ")?;
                out.write_all(std::fs::read_link(&entry.path)?.as_os_str().as_bytes())?;
            }
            writeln!(out)?;
        }
        Ok(())
    }

    fn size(&self, bytes: u64) -> String {
        if !self.human_readable || bytes < 1024 {
            return bytes.to_string();
        }
        let mut size = bytes as f64;
        let mut units = "KMGTPE".chars();
        let mut unit = ' ';
        while size >= 1024.0 {
            size /= 1024.0;
            unit = units.next().expect("no size is past the last unit");
        }
        format!("{size:.1}{unit}")
    }
}

/// The entry for `path` itself, which whoever may list it, or the folder it is
/// in, may see.
fn named(held: &HeldProgram, path: &Path) -> io::Result<Entry> {
    let folder = match path.parent() {
        Some(folder) if folder.as_os_str().is_empty() => Some(Path::new(".")),
        folder => folder,
    };
    if held.lists(path) || folder.is_some_and(|folder| held.lists(folder)) {
        Entry::new(path.into(), path.into())
    } else {
        Err(refused())
    }
}

fn refused() -> io::Error {
    io::Error::other("this command may not list it")
}

/// Say that `path` was not listed, and give `code`.
fn not_listed(path: &Path, error: &io::Error, code: u8) -> u8 {
    eprintln!("{LIST}: {}: {error}", path.display());
    code
}

/// The kind of a file and its permissions, as in `drwxr-xr-x`.
fn permissions(mode: u32) -> String {
    let kind = match mode & libc::S_IFMT {
        libc::S_IFDIR => 'd',
        libc::S_IFLNK => 'l',
        libc::S_IFIFO => 'p',
        libc::S_IFSOCK => 's',
        libc::S_IFBLK => 'b',
        libc::S_IFCHR => 'c',
        _ => '-',
    };
    let allowed = "rwxrwxrwx".chars().enumerate();
    std::iter::once(kind)
        .chain(allowed.map(|(index, letter)| {
            if mode & (0o400 >> index) == 0 {
                '-'
            } else {
                letter
            }
        }))
        .collect()
}
