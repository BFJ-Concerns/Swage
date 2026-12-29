//! The whole machine to write in, as Codex's sandbox can be told of it.
//!
//! Its sandbox takes `:root` as writable only with nothing narrower named
//! beside it: it puts places of its own at the top of each folder it opens,
//! which it cannot do at the root of a machine that is not its user's. Where
//! something is held back, the folders its user can write in are named one
//! by one, and the rest of the machine it could not have written in anyway.
//! The deepest place named decides, so none is named inside a place that is
//! held back: naming it would open it again.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use super::confinement::Access;
use crate::turn::may_write_here;

/// How far below the root a folder is looked for: a home, a mounted disk, or
/// one mounted under a folder of its user's.
const DEPTH: usize = 3;
/// What the system keeps at the root that is not files on a disk.
const NOT_FILES: [&str; 4] = ["dev", "proc", "run", "sys"];

/// `places` with the root as Codex is to be told of it, and how far the root
/// itself is open.
pub(super) fn told(places: &BTreeMap<PathBuf, Access>) -> (Access, BTreeMap<PathBuf, Access>) {
    let root = Path::new("/");
    let mut places = places.clone();
    let open = places.remove(root).unwrap_or(Access::Read);
    if open != Access::Write {
        return (open, places);
    }
    if places.values().all(|access| *access == Access::Write) {
        return (open, BTreeMap::new());
    }
    let mut folders = Vec::new();
    let held_back = |folder: &Path| {
        places
            .get(folder)
            .is_some_and(|access| *access != Access::Write)
    };
    writable_under(root, DEPTH, &held_back, &mut folders);
    for folder in folders {
        places.entry(folder).or_insert(Access::Write);
    }
    (Access::Read, places)
}

/// The outermost folders under `parent` that this process may write in and
/// that no place `held_back` is or holds.
fn writable_under(
    parent: &Path,
    depth: usize,
    held_back: &impl Fn(&Path) -> bool,
    found: &mut Vec<PathBuf>,
) {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        // A link's folder is found where it is.
        let is_folder = entry.file_type().is_ok_and(|kind| kind.is_dir());
        let at_root = parent.parent().is_none();
        if !is_folder || at_root && NOT_FILES.map(OsStr::new).contains(&&*entry.file_name()) {
            continue;
        }
        let folder = entry.path();
        if held_back(&folder) {
            continue;
        }
        if may_write_here(&folder) {
            found.push(folder);
        } else if depth > 1 {
            writable_under(&folder, depth - 1, held_back, found);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_root_is_named_writable_only_with_nothing_held_back() {
        let all = BTreeMap::from([("/".into(), Access::Write), ("/work".into(), Access::Write)]);
        let (root, places) = told(&all);
        assert!(root == Access::Write && places.is_empty());

        let home = tempfile::tempdir().unwrap();
        let private = home.path().join("private");
        let some = BTreeMap::from([
            ("/".into(), Access::Write),
            (private.clone(), Access::Hidden),
        ]);
        let (root, places) = told(&some);
        assert!(root == Access::Read);
        assert!(places[&private] == Access::Hidden);
        // The temporary directory's own place is open by one of its parents.
        let open = home
            .path()
            .ancestors()
            .find_map(|folder| places.get(folder));
        assert!(open == Some(&Access::Write), "{:?}", places.keys());

        let given = BTreeMap::from([("/work".into(), Access::Write)]);
        let (root, places) = told(&given);
        assert!(root == Access::Read && places.len() == 1);
    }

    /// Codex goes by the deepest place it is told of, so one named inside a
    /// folder held back would be open.
    #[test]
    fn nothing_inside_a_folder_held_back_is_named_writable() {
        // The outermost folder around the checkout: `/home`, where the person
        // may write in what it holds and not in it.
        let outer = Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .take_while(|folder| folder.parent().is_some())
            .last()
            .unwrap();
        for held_as in [Access::Hidden, Access::Read] {
            let some =
                BTreeMap::from([("/".into(), Access::Write), (outer.to_path_buf(), held_as)]);
            let (_, places) = told(&some);
            let inside: Vec<_> = places
                .keys()
                .filter(|named| *named != outer && named.starts_with(outer))
                .collect();
            assert!(inside.is_empty(), "{inside:?}");
        }
    }
}
