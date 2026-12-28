//! The local sockets a sandboxed command may connect to.
//!
//! A program that listens on a Unix socket runs outside the sandbox, as the
//! person or as root, and does what it is asked: the session bus starts
//! programs, Docker's starts them as root, a terminal multiplexer or a
//! compositor types into the person's own windows. The sandbox sees the host's
//! files, sockets among them, and a read-only mount does not stop a
//! connection, so a command is refused every socket but those named here and
//! in the policy ([`SandboxConfig::reachable_sockets`]).
//!
//! Two layers hold that. Landlock refuses the connection where the kernel
//! can (ABI 9, Linux 7.1), whenever the socket was made. On an older kernel
//! the mount layer covers each socket found as the sandbox starts. A socket
//! made later is not among them, nor is one outside `/run` that its server
//! bound by a relative path, which the kernel's table does not resolve.

use std::collections::BTreeSet;
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};

use crate::bubblewrap::own_filesystems;
use crate::config::SandboxConfig;

/// The system's own lookups of host names, users and groups. A program asks
/// them through the C library without choosing to, and they answer and do
/// nothing else.
const LOOKUP_SERVICES: &[&str] = &[
    "/run/systemd/resolve",
    "/run/systemd/userdb",
    "/run/nscd",
    "/run/nslcd",
    "/run/avahi-daemon/socket",
    "/run/samba/winbindd",
    "/var/lib/sss/pipes/nss",
];

/// Where the system and its services keep their sockets.
const SERVICE_SOCKETS: &str = "/run";

/// How deep [`SERVICE_SOCKETS`] is searched, and how many entries it reads.
const SEARCH_DEPTH: usize = 6;
const SEARCH_LIMIT: usize = 20_000;

/// Every path a command under `config` may connect to a socket at or
/// beneath, beside the sockets its own sandbox makes.
pub(crate) fn reachable(config: &SandboxConfig) -> Vec<PathBuf> {
    LOOKUP_SERVICES
        .iter()
        .map(PathBuf::from)
        .chain(config.reachable_sockets.iter().cloned())
        // The rule and the mount both apply to the file itself, so a link
        // to a socket is granted by what it points at.
        .map(|path| path.canonicalize().unwrap_or(path))
        .collect()
}

/// The sockets, and folders of them, that `config` names and this machine
/// has, for the mount layer to show the sockets an overlay hides: each by the
/// name it was given, by that name in the folder a linked folder leads to,
/// and by the one a link leads to, since a program may open any of them. A
/// name that climbs with `..` is shown by the others alone, which name the
/// same file. A filesystem the sandbox has of its own, and its shared
/// memory, are left out: a command needs those to be its own.
pub(crate) fn named(config: &SandboxConfig) -> Vec<PathBuf> {
    let mut named = BTreeSet::new();
    for path in &config.reachable_sockets {
        let Ok(target) = path.canonicalize() else {
            continue;
        };
        if !(target.is_dir() || is_socket(&target)) {
            continue;
        }
        if let (Some(folder), Some(name)) = (path.parent(), path.file_name())
            && let Ok(folder) = folder.canonicalize()
        {
            named.insert(folder.join(name));
        }
        if !path
            .components()
            .any(|part| part == std::path::Component::ParentDir)
        {
            named.insert(path.clone());
        }
        named.insert(target);
    }
    named.retain(|path| {
        path != Path::new("/dev/shm")
            && !own_filesystems(config)
                .iter()
                .any(|own| path == Path::new(own))
    });
    named.into_iter().collect()
}

/// The sockets in `folder`, each by its path through it, a link to another
/// of them included. A socket is permission to connect and nothing more, so
/// this is all that a folder named for its sockets shows of a hidden place.
/// Swage's own are left out: a sandbox is given those it needs by name, and
/// they come and go with every sandbox, whatever a person's services do.
pub(crate) fn sockets_in(folder: &Path) -> Vec<PathBuf> {
    let mut found = BTreeSet::new();
    let mut links = BTreeSet::new();
    let mut entries_left = SEARCH_LIMIT;
    sockets_under(
        folder,
        SEARCH_DEPTH,
        &mut entries_left,
        &mut found,
        &mut links,
    );
    if entries_left == 0 {
        tracing::warn!(
            folder = %folder.display(),
            "too many files to find every local socket in a listed folder; some may stay out of the sandbox"
        );
    }
    if let Ok(place) = folder.canonicalize() {
        found.extend(links.into_iter().filter(|link| {
            link.canonicalize()
                .is_ok_and(|target| target.starts_with(&place) && is_socket(&target))
        }));
    }
    let own = own_folders();
    found.retain(|socket| {
        !socket
            .parent()
            .and_then(|parent| parent.canonicalize().ok())
            .is_some_and(|parent| own.contains(&parent))
    });
    found.into_iter().collect()
}

/// The sockets on this machine a command under `config` could connect to
/// and may not, for the mount layer to cover. The folders Swage keeps its own
/// in stand for those inside: each belongs to one sandbox and goes when that
/// ends, and one that is gone by the time it is covered stops the command.
pub(crate) fn refused(config: &SandboxConfig) -> Vec<PathBuf> {
    let reachable = reachable(config);
    let own = own_folders();
    listening()
        .into_iter()
        .filter(|socket| !own.iter().any(|folder| socket.starts_with(folder)))
        .chain(own.iter().cloned())
        .filter(|path| !reachable.iter().any(|open| path.starts_with(open)))
        .collect()
}

/// The folders on this machine that Swage makes its own sockets in.
fn own_folders() -> Vec<PathBuf> {
    crate::socket::own_socket_roots()
        .filter_map(|root| root.canonicalize().ok())
        .collect()
}

/// The most paths one text is searched for.
const NAMED_PATHS_LIMIT: usize = 500;

/// The sockets on this machine, open to this user, that `text` names by an
/// absolute path, or by one from `~/` or `$HOME/`: each as the text spells
/// it, once however many of its names appear. Says what a command that
/// failed was trying to reach. Reads the filesystem once for each path.
pub fn sockets_named_in(text: &str, home: &Path) -> Vec<PathBuf> {
    let home = home.display().to_string();
    let text = text
        .replace("${HOME}/", &format!("{home}/"))
        .replace("$HOME/", &format!("{home}/"))
        .replace("~/", &format!("{home}/"));
    let mut tried = BTreeSet::new();
    let mut found = BTreeSet::new();
    let mut named = Vec::new();
    for word in text.split(|c: char| c.is_whitespace() || "\"'`<>()[]{},;=|&".contains(c)) {
        // `unix:///run/engine.sock`, `UNIX-CONNECT:/run/engine.sock`.
        let Some(start) = word.find('/') else {
            continue;
        };
        let path = word[start..].trim_end_matches(['.', ':']);
        if !tried.insert(path) {
            continue;
        }
        if tried.len() > NAMED_PATHS_LIMIT {
            break;
        }
        let Ok(target) = Path::new(path).canonicalize() else {
            continue;
        };
        if is_socket(&target) && may_connect(&target) && found.insert(target) {
            // Without the empty parts a `scheme://` leaves in front.
            named.push(Path::new(path).components().collect());
        }
    }
    named
}

/// Whether a command under `config` is kept from the socket at `path`, which
/// exists on this machine.
pub fn refuses_socket(config: &SandboxConfig, path: &Path) -> bool {
    path.canonicalize().is_ok_and(|target| {
        !reachable(config)
            .iter()
            .any(|allowed| target.starts_with(allowed))
    })
}

/// Sockets on this machine that this user can connect to: those the system
/// keeps in its runtime directory, whichever container or namespace listens
/// on them, and those the kernel lists as bound anywhere else.
fn listening() -> BTreeSet<PathBuf> {
    let mut found = BTreeSet::new();
    let mut entries_left = SEARCH_LIMIT;
    sockets_under(
        Path::new(SERVICE_SOCKETS),
        SEARCH_DEPTH,
        &mut entries_left,
        &mut found,
        &mut BTreeSet::new(),
    );
    if entries_left == 0 {
        tracing::warn!(
            directory = SERVICE_SOCKETS,
            "too many files to find every local socket; some may stay reachable from the sandbox"
        );
    }
    if let Ok(table) = std::fs::read_to_string("/proc/net/unix") {
        found.extend(bound_paths(&table).filter_map(|path| path.canonicalize().ok()));
    }
    found.retain(|path| is_socket(path) && may_connect(path));
    found
}

/// Search `directory` for sockets, and for links, which are not followed,
/// until `entries_left` runs out.
fn sockets_under(
    directory: &Path,
    depth: usize,
    entries_left: &mut usize,
    found: &mut BTreeSet<PathBuf>,
    links: &mut BTreeSet<PathBuf>,
) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        if *entries_left == 0 {
            return;
        }
        *entries_left -= 1;
        // The entry's own type: a link is not followed.
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_socket() {
            found.insert(entry.path());
        } else if kind.is_symlink() {
            links.insert(entry.path());
        } else if kind.is_dir() && depth > 0 {
            sockets_under(&entry.path(), depth - 1, entries_left, found, links);
        }
    }
}

/// The paths in the kernel's table of Unix sockets, whose last column is
/// the path a socket is bound at, `@` first where it has no file.
fn bound_paths(table: &str) -> impl Iterator<Item = PathBuf> + '_ {
    table.lines().skip(1).filter_map(|line| {
        let start = line.find(" /")? + 1;
        Some(PathBuf::from(&line[start..]))
    })
}

pub(crate) fn is_socket(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_socket())
}

/// Connecting needs write access to the socket and passage to it. A socket
/// this user cannot reach is closed already, and bubblewrap could not find
/// it to cover it.
fn may_connect(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // Safety: `path` is a NUL-terminated string that outlives the call.
    unsafe { libc::access(path.as_ptr(), libc::W_OK) == 0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    fn config(reachable: &[&Path]) -> SandboxConfig {
        let mut config = SandboxConfig::builder()
            .working_directory("/tmp/agent")
            .build()
            .unwrap();
        config.reachable_sockets = reachable.iter().map(|path| path.to_path_buf()).collect();
        config
    }

    #[test]
    fn a_listening_socket_is_refused_unless_the_policy_names_it_or_a_folder_above_it() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let socket = root.join("engine with a space.sock");
        let _listener = UnixListener::bind(&socket).unwrap();
        let link = root.join("link.sock");
        std::os::unix::fs::symlink(&socket, &link).unwrap();

        assert!(refused(&config(&[])).contains(&socket));
        for named in [&socket, &root, &link] {
            assert!(
                !refused(&config(&[named])).contains(&socket),
                "{} opens it",
                named.display()
            );
        }
        assert!(refused(&config(&[&root.join("other")])).contains(&socket));
    }

    /// Else a sandbox whose own sockets lie in a listed folder would differ
    /// from what it was started with at every look.
    #[tokio::test]
    async fn a_listed_folder_holds_none_of_the_sockets_swage_makes() {
        let (own, _listener) = crate::SocketManager::create("swage-listed-test").unwrap();
        let root = own.path().parent().unwrap();
        assert!(own.path().exists());
        assert_eq!(sockets_in(root), Vec::<PathBuf>::new());
    }

    #[test]
    fn a_socket_in_a_linked_folder_is_named_as_it_was_listed_and_as_it_resolves() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("real")).unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join("linked")).unwrap();
        let _listener = UnixListener::bind(root.join("real/engine.sock")).unwrap();

        assert_eq!(
            named(&config(&[&root.join("linked/engine.sock")])),
            [
                root.join("linked/engine.sock"),
                root.join("real/engine.sock")
            ]
        );
        assert_eq!(
            named(&config(&[&root.join("linked/../real/engine.sock")])),
            [root.join("real/engine.sock")]
        );
    }

    #[test]
    fn a_text_names_the_sockets_it_spells_out_and_nothing_else() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let engine = root.join("engine.sock");
        let _engine = UnixListener::bind(&engine).unwrap();
        let _database = UnixListener::bind(root.join("db.sock")).unwrap();
        std::os::unix::fs::symlink(&engine, root.join("link.sock")).unwrap();
        std::fs::write(root.join("file"), "").unwrap();

        let shown = root.display();
        let text = format!(
            "dial unix {shown}/engine.sock: connect: permission denied\n\
             DOCKER_HOST=unix://{shown}/link.sock {shown}/file {shown}/absent.sock\n\
             connect('~/db.sock')."
        );
        assert_eq!(
            sockets_named_in(&text, &root),
            [engine.clone(), root.join("db.sock")]
        );
        assert!(refuses_socket(&config(&[]), &engine));
        assert!(!refuses_socket(
            &config(&[&root.join("link.sock")]),
            &engine
        ));
        assert!(!refuses_socket(&config(&[&root]), &engine));
    }

    #[test]
    fn only_sockets_with_a_file_are_read_from_the_kernels_table() {
        let table = "Num       RefCount Protocol Flags    Type St Inode Path\n\
            0000000000000000: 00000002 00000000 00010000 0001 01 21 /run/user/1000/bus\n\
            0000000000000000: 00000002 00000000 00010000 0001 01 22 @/tmp/.X11-unix/X0\n\
            0000000000000000: 00000003 00000000 00000000 0001 03 23\n";
        assert_eq!(
            bound_paths(table).collect::<Vec<_>>(),
            [PathBuf::from("/run/user/1000/bus")]
        );
    }
}
