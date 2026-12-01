//! Filesystem authority from workspace attachments and scoped location answers.
//! Paths are absolute, with existing components resolved on the execution host.

use std::path::{Path, PathBuf};
use swage_protocol::client::question::LocationAccess;

/// An attachment's declared access. Trust controls its grants. A read-only
/// attachment also limits writes reached through another grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspacePathAccess {
    pub path: PathBuf,
    pub is_trusted: bool,
    pub can_read: bool,
    pub can_write: bool,
}

pub struct FilesystemAuthority<'a> {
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
    /// A native retry uses the granting root for this call. A sandbox resolves
    /// read and write at each named attachment and answer root before mounting
    /// it, retaining the private masks between those roots. A write restriction
    /// alone confers no read access. Baseline sandbox mounts are separate.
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
            .filter(|root| target.starts_with(root))
            .filter(|root| private.is_none_or(|mask| root.starts_with(mask)))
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
