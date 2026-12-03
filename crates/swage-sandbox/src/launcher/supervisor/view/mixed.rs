//! Access decisions inside a mediated project tree. The backend supplies
//! resolved objects and directory slots from one stable namespace operation.
//! See the worked layout in `systemd/mixed-tree.md`.

use std::io;
use std::os::fd::{AsFd, BorrowedFd};
use std::path::Path;

use swage_protocol::client::question::LocationAccess;

/// An effective grant whose host object the supervisor has already resolved.
pub(super) struct PinnedGrant<'a> {
    pub destination: &'a Path,
    pub backing: BorrowedFd<'a>,
    pub access: LocationAccess,
}

/// Installation-owned backend for mixed exports. Its catalogue covers aliases
/// across the placement, including names outside the tree being mounted.
pub(super) trait MixedTreeServer {
    /// AsFd borrows the *projected* directory. Dropping the lease after the
    /// worker stops releases the filesystem and the retained backing pins.
    type Lease: AsFd;

    /// Prepare the tree rooted at `root` with the placement's complete set
    /// of grants. Read-only boundaries limit writes independently of grants.
    /// Every operator exclusion is an installation-owned object.
    /// Return an error before handoff if the view cannot enforce its policy.
    fn project(
        &self,
        root: &PinnedGrant<'_>,
        grants: &[PinnedGrant<'_>],
        read_only: &[BorrowedFd<'_>],
        operator_only: &[BorrowedFd<'_>],
    ) -> io::Result<Self::Lease>;
}

/// Rights on a pinned object, in increasing order of authority.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum Access {
    Hidden,
    ReadOnly,
    Writable,
}

impl Access {
    /// Intersect the grant at this name with the ceilings on the same backing
    /// object through all its names. Supply None for unknown provenance.
    /// An empty set of known names confers no access.
    pub(super) fn through_aliases(self, ceilings: impl IntoIterator<Item = Option<Self>>) -> Self {
        let ceiling = ceilings
            .into_iter()
            .map(|ceiling| ceiling.unwrap_or(Self::Hidden))
            .min()
            .unwrap_or(Self::Hidden);
        self.min(ceiling)
    }
}

/// One name in a pinned parent. A hidden entry stays occupied even though
/// lookup and directory enumeration omit it. A boundary's name, and every
/// name leading to it, stays fixed even while its parent accepts new entries.
#[derive(Clone, Copy)]
pub(super) enum Slot {
    Reserved,
    Vacant { parent: Access },
    Occupied { parent: Access, object: Access },
}

impl Slot {
    /// Exclusive creation of a new file or directory.
    pub(super) fn permits_create(self) -> bool {
        matches!(
            self,
            Self::Vacant {
                parent: Access::Writable
            }
        )
    }

    /// Ordinary rename, including atomic replacement. The filesystem applies
    /// its own type, ancestry, emptiness and rename-flag checks as well.
    pub(super) fn permits_rename_to(self, destination: Self) -> bool {
        self.permits_removal() && (destination.permits_create() || destination.permits_removal())
    }

    pub(super) fn permits_removal(self) -> bool {
        matches!(
            self,
            Self::Occupied {
                parent: Access::Writable,
                object: Access::Writable
            }
        )
    }
}
