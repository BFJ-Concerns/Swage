//! What a session may reach on this machine, asked of one path at a time.

use std::path::{Path, PathBuf};

use swage_sandbox::SandboxConfig;

/// How far a place is open.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Access {
    Hidden,
    Read,
    Write,
}

/// The places `reach` says something about. At one place the first stands: a
/// read-only grant over a write grant, and both over a mask, as in the
/// session's own sandbox. A file the session sees a stand-in for is hidden,
/// since a program would see the file itself.
fn places(reach: &SandboxConfig) -> impl Iterator<Item = (&Path, Access)> {
    let each = |paths, access| <[PathBuf]>::iter(paths).map(move |path| (path.as_path(), access));
    reach
        .substituted_files
        .iter()
        .map(|file| (file.path.as_path(), Access::Hidden))
        .chain(each(&reach.read_only_paths, Access::Read))
        .chain(each(&reach.write_paths, Access::Write))
        .chain(each(&reach.masked_paths, Access::Hidden))
}

/// The access of the deepest place holding `path`, whose links are resolved.
/// What no place holds is readable, as in the session's sandbox.
fn access(reach: &SandboxConfig, path: &Path) -> Access {
    path.ancestors()
        .find_map(|place| places(reach).find(|(at, _)| *at == place))
        .map_or(Access::Read, |(_, access)| access)
}

pub(super) fn may_read(reach: &SandboxConfig, path: &Path) -> bool {
    access(reach, path) != Access::Hidden
}

pub(super) fn may_write(reach: &SandboxConfig, path: &Path) -> bool {
    access(reach, path) == Access::Write
}

/// Whether a sandbox that lets a command write anywhere in `roots`, and
/// shows it nothing else a person owns, keeps it inside `reach`: every root
/// is the session's to write, with nothing narrower inside.
pub(super) fn holds_whole(reach: &SandboxConfig, roots: &[PathBuf]) -> bool {
    roots.iter().all(|root| {
        may_write(reach, root)
            && !places(reach)
                .any(|(place, access)| access != Access::Write && place.starts_with(root))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reach(write: &[&str], read_only: &[&str], masked: &[&str]) -> SandboxConfig {
        let paths = |paths: &[&str]| paths.iter().map(PathBuf::from).collect();
        SandboxConfig {
            write_paths: paths(write),
            read_only_paths: paths(read_only),
            masked_paths: paths(masked),
            ..SandboxConfig::builder()
                .working_directory("/work")
                .build()
                .unwrap()
        }
    }

    #[test]
    fn the_deepest_place_holding_a_path_decides_for_it() {
        let reach = reach(&["/work"], &["/work/.git"], &["/home", "/work/.env"]);
        assert!(may_write(&reach, Path::new("/work/src/main.rs")));
        assert!(!may_write(&reach, Path::new("/work/.git/config")));
        assert!(may_read(&reach, Path::new("/work/.git/config")));
        assert!(!may_read(&reach, Path::new("/work/.env")));
        assert!(!may_read(&reach, Path::new("/home/someone/notes")));
        assert!(may_read(&reach, Path::new("/etc/hostname")));
        assert!(!may_write(&reach, Path::new("/etc/hostname")));
    }

    #[test]
    fn a_root_with_a_narrower_place_inside_is_not_held_whole() {
        let roots = [PathBuf::from("/work")];
        assert!(holds_whole(&reach(&["/work"], &[], &["/home"]), &roots));
        assert!(!holds_whole(
            &reach(&["/work"], &["/work/.git"], &[]),
            &roots
        ));
        assert!(!holds_whole(
            &reach(&["/work"], &[], &["/work/.env"]),
            &roots
        ));
        assert!(!holds_whole(&reach(&[], &[], &[]), &roots));
    }
}
