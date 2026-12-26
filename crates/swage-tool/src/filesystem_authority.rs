//! Filesystem authority from workspace attachments and scoped location answers.
//! Paths are absolute, with existing components resolved on the execution host.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use swage_protocol::client::{permission::PermissionPreset, question::LocationAccess};

/// An attachment's declared access. Trust controls its grants. A read-only
/// attachment also limits writes reached through another grant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspacePathAccess {
    pub path: PathBuf,
    pub is_trusted: bool,
    pub can_read: bool,
    pub can_write: bool,
}

pub struct FilesystemAuthority<'a> {
    /// Independent write grants of this consumer. A workspace lookup includes
    /// its managed scratch root. A sandbox projection also includes its git
    /// metadata, caches, temporary directory and output storage. These extra
    /// mounts confer no authority on native tools or working-directory choices.
    pub writable_roots: &'a [PathBuf],
    /// All current attachments, including the active workspace and untrusted
    /// attachments whose write restriction still applies.
    pub attachments: &'a [WorkspacePathAccess],
    /// Original location subjects whose answer scope includes this session.
    pub remembered: &'a [(PathBuf, LocationAccess)],
    /// Each separately masked location, including masks inside other masks.
    pub masked_paths: &'a [PathBuf],
}

#[derive(Debug, PartialEq, Eq)]
pub enum LocationDecision<'a> {
    /// The named root through which this particular access reaches the target.
    Granted(&'a Path),
    /// A location answer cannot authorise this write.
    ReadOnlyWorkspace(&'a Path),
    /// This access would need a further grant.
    Unanswered,
}

impl<'a> FilesystemAuthority<'a> {
    /// Compute the command's bind levels after collecting *all* independent
    /// write roots (scratch, git metadata, caches, temp and output storage).
    /// Replace the candidate write set with this projection. Keep private
    /// masks, runtime read-only binds and substituted files in the mount plan.
    ///
    /// Resolve both levels at every change of authority. A read answer below
    /// a writable root keeps the write. A read-only attachment can restrict
    /// that root, a child within it, or an independent mount deeper inside it.
    pub fn sandbox_mounts(&self, preset: PermissionPreset) -> BTreeMap<&'a Path, LocationAccess> {
        let roots = self
            .attachments
            .iter()
            .filter(|attachment| attachment.is_trusted || !attachment.can_write)
            .map(|attachment| attachment.path.as_path())
            .chain(self.remembered.iter().map(|(path, _)| path.as_path()))
            .chain(self.writable_roots.iter().map(PathBuf::as_path));
        roots
            .filter_map(|path| {
                self.sandbox_access(path, preset)
                    .map(|access| (path, access))
            })
            .collect()
    }

    /// Access at one mount point, including the command's working directory.
    pub fn sandbox_access(&self, path: &Path, preset: PermissionPreset) -> Option<LocationAccess> {
        let granted = |access| matches!(self.resolve(path, access), LocationDecision::Granted(_));
        if preset.allows_changes() && granted(LocationAccess::Write) {
            Some(LocationAccess::Write)
        } else if granted(LocationAccess::Read) {
            Some(LocationAccess::Read)
        } else {
            None
        }
    }

    /// Whether a previously opened root covers the request and its private boundary.
    pub fn root_covers(root: &Path, target: &Path, private: Option<&Path>) -> bool {
        target.starts_with(root) && private.is_none_or(|mask| root.starts_with(mask))
    }

    /// The root through which this consumer reaches the target for this access.
    pub fn resolve(&self, target: &Path, access: LocationAccess) -> LocationDecision<'a> {
        if access == LocationAccess::Write {
            let attachment = self
                .attachments
                .iter()
                .filter(|attachment| attachment.is_trusted || !attachment.can_write)
                .filter(|attachment| target.starts_with(&attachment.path))
                .max_by_key(|attachment| {
                    (attachment.path.components().count(), !attachment.can_write)
                });
            if let Some(attachment) = attachment
                && !attachment.can_write
            {
                return LocationDecision::ReadOnlyWorkspace(&attachment.path);
            }
        }

        let private = self
            .masked_paths
            .iter()
            .filter(|mask| target.starts_with(mask))
            .max_by_key(|mask| mask.components().count());
        let workspaces = self
            .attachments
            .iter()
            .filter(|attachment| attachment.is_trusted)
            .filter(|attachment| {
                attachment.can_write || (access == LocationAccess::Read && attachment.can_read)
            })
            .map(|attachment| attachment.path.as_path());
        let answers = self
            .remembered
            .iter()
            .filter(|(_, level)| level.includes(access))
            .map(|(root, _)| root.as_path());
        workspaces
            .chain(answers)
            .chain(self.writable_roots.iter().map(PathBuf::as_path))
            .filter(|root| Self::root_covers(root, target, private.map(PathBuf::as_path)))
            .max_by_key(|root| root.components().count())
            .map_or(LocationDecision::Unanswered, LocationDecision::Granted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use LocationAccess::{Read, Write};
    use LocationDecision::{Granted, ReadOnlyWorkspace, Unanswered};

    #[test]
    fn answers_and_attachment_limits_apply_to_the_complete_sandbox_write_set() {
        let cache = Path::new("/build/cache");
        let packages = cache.join("packages");
        let reference = cache.join("reference");
        let output = reference.join("output");
        let authority = FilesystemAuthority {
            writable_roots: &[cache.into(), output.clone()],
            attachments: &[WorkspacePathAccess {
                path: reference.clone(),
                is_trusted: false,
                can_read: true,
                can_write: false,
            }],
            remembered: &[(packages.clone(), Read)],
            masked_paths: &[],
        };

        let mounts = authority.sandbox_mounts(PermissionPreset::Workspace);
        assert_eq!(mounts[packages.as_path()], Write);
        assert_eq!(mounts[reference.as_path()], Read);
        assert_eq!(mounts[output.as_path()], Read);
        assert!(
            authority
                .sandbox_mounts(PermissionPreset::ReadOnly)
                .values()
                .all(|access| *access == Read)
        );
    }

    #[test]
    fn a_named_private_location_opens_within_the_workspace_level() {
        let project = Path::new("/work/project");
        let private = project.join("private");
        let target = private.join("notes");
        let attachments = [WorkspacePathAccess {
            path: project.into(),
            is_trusted: true,
            can_read: true,
            can_write: false,
        }];
        let answers = [(PathBuf::from("/work"), Write), (private.clone(), Write)];
        let masks = [private.clone()];
        let authority = FilesystemAuthority {
            writable_roots: &[],
            attachments: &attachments,
            remembered: &answers[..1],
            masked_paths: &masks,
        };
        assert_eq!(authority.resolve(&target, Read), Unanswered);

        let named = FilesystemAuthority {
            remembered: &answers,
            ..authority
        };
        assert_eq!(named.resolve(&target, Read), Granted(&private));
        assert_eq!(named.resolve(&target, Write), ReadOnlyWorkspace(project));
    }
}
