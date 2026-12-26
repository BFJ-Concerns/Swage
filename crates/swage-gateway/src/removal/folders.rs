//! What becomes of the folders Swage made for a conversation that is
//! deleted.
//!
//! A conversation's agent keeps files in a folder Swage made for it
//! ([`crate::turn::session_own_folders`]). A person who deletes the
//! conversation to be rid of it expects those files gone with it, so the
//! folder is removed. It is the conversation's alone only as Swage made it,
//! and other things can come to sit in it or lead out of it, none of which
//! may go with it:
//!
//! - a folder a person attached to a topic, inside it or around it;
//! - a folder another conversation was placed in to work, as a workflow's
//!   worker is;
//! - a place the person allowed other conversations to use;
//! - a link put where the folder was, which leads somewhere else;
//! - something mounted in it: another filesystem, or a folder bound there
//!   from the same one.
//!
//! A folder any of these holds is left where it is, and the deletion says
//! so with the reason ([`KeptFolder`]). Links inside a folder that is
//! removed are removed as links: nothing is followed out of it. Each helper's
//! folder belongs to its own conversation, which outlives its parent.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use swage_core::GatewayError;
use swage_protocol::client::conversation::KeptFolder;
use swage_protocol::client::question::{QuestionSubject, RememberedFor};
use swage_storage::{Session, SessionListing};
use uuid::Uuid;

use crate::state::AppState;

/// What was done with the folders of the conversations a deletion took.
#[derive(Debug, Default)]
pub(super) struct Outcome {
    pub(super) removed: Vec<String>,
    pub(super) kept: Vec<KeptFolder>,
}

impl Outcome {
    /// Only a missing path can be omitted. Leave an uninspectable path
    /// alone and tell the person why its contents may still be there.
    fn inspect(&mut self, path: &Path) -> Option<std::fs::Metadata> {
        match path.symlink_metadata() {
            Ok(metadata) => Some(metadata),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                self.kept
                    .push(kept(path, format!("Swage could not check it ({error})")));
                None
            }
        }
    }
}

/// Locate every candidate while the session still has its metadata.
pub(super) fn of_session(
    root: &Path,
    scope: &swage_core::ScopeLocation,
    session: &Session,
) -> Vec<PathBuf> {
    crate::turn::session_own_folders(root, scope, session.id, session.metadata.as_ref())
}

/// A folder a person attached to a topic.
#[derive(Debug)]
pub(super) struct Attached {
    label: String,
    path: PathBuf,
}

/// Every folder attached to any topic, read before a deletion takes a
/// topic's attachments with it: a folder a person attached is theirs
/// whether or not its topic survives.
pub(super) async fn attached_folders(state: &AppState) -> Result<Vec<Attached>, GatewayError> {
    let mut attached = Vec::new();
    for topic in state.topic_store.list_scopes().await? {
        for attachment in state
            .storage
            .list_workspace_attachments_by_topic(topic.id)
            .await?
        {
            for path in [&attachment.path, &attachment.canonical_path] {
                if !path.is_empty() {
                    attached.push(Attached {
                        label: attachment.label.clone(),
                        path: PathBuf::from(path),
                    });
                }
            }
        }
    }
    Ok(attached)
}

/// Remove each of `folders` that nothing else holds, and say why each of
/// the others was left. Called once the conversations in `deleted` are
/// gone, so what the conversations that remain use is read as it now is.
pub(super) async fn remove(
    state: &AppState,
    mut folders: Vec<PathBuf>,
    deleted: &HashSet<Uuid>,
    attached: &[Attached],
) -> Outcome {
    let mut outcome = Outcome::default();
    folders.retain(|folder| outcome.inspect(folder).is_some());
    if folders.is_empty() {
        return outcome;
    }
    let others = match holds_of_others(state, deleted, attached).await {
        Ok(others) => others,
        Err(error) => {
            // Without knowing what else uses a folder, none is removed.
            tracing::warn!(%error, "cannot read what else uses a deleted conversation's folder; it is left");
            let because =
                "Swage could not check whether anything else uses it, so left it".to_owned();
            outcome.kept.extend(
                folders
                    .into_iter()
                    .map(|folder| kept(&folder, because.clone())),
            );
            return outcome;
        }
    };
    for folder in folders {
        let data_root = state.config_root.clone();
        let holds = others.clone();
        let target = folder.clone();
        let removed = tokio::task::spawn_blocking(move || remove_one(&data_root, &target, &holds))
            .await
            .unwrap_or_else(|error| Err(format!("it could not be removed ({error})")));
        match removed {
            Ok(()) => outcome.removed.push(folder.to_string_lossy().into_owned()),
            Err(because) => outcome.kept.push(kept(&folder, because)),
        }
    }
    outcome
}

/// The topic directory may contain files the person wrote. So can
/// scratch folders with no surviving owner, including scripts' work and
/// helpers from older releases. Name them without deleting by guesswork.
pub(super) fn report_topic(root: &Path, scope: &swage_core::ScopeLocation, outcome: &mut Outcome) {
    let data = scope.data_dir(root);
    if outcome.inspect(&data).is_some() {
        outcome.kept.push(kept(
            &data,
            "it holds the topic’s settings, agents and memory".into(),
        ));
    }
    let scratch = scope.scratch_dir(root);
    let sessions = scratch.join(crate::turn::SESSION_FOLDERS_DIR);
    for path in [&scratch, &sessions] {
        let Some(metadata) = outcome.inspect(path) else {
            return;
        };
        if metadata.is_symlink() {
            outcome
                .kept
                .push(kept(path, "a link leads elsewhere".into()));
            return;
        }
    }
    let entries = match std::fs::read_dir(&sessions) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => {
            outcome
                .kept
                .push(kept(&sessions, format!("it could not be read ({error})")));
            return;
        }
    };
    let reported: HashSet<_> = outcome
        .kept
        .iter()
        .map(|folder| folder.path.clone())
        .collect();
    for entry in entries {
        let path = match entry {
            Ok(entry) => entry.path(),
            Err(error) => {
                outcome.kept.push(kept(
                    &sessions,
                    format!("its contents could not all be read ({error})"),
                ));
                break;
            }
        };
        if !reported.contains(path.to_string_lossy().as_ref()) {
            outcome.kept.push(kept(
                &path,
                "it may contain files from a schedule or earlier work".into(),
            ));
        }
    }
}

fn kept(folder: &Path, because: String) -> KeptFolder {
    KeptFolder {
        path: folder.to_string_lossy().into_owned(),
        because,
    }
}

/// A place something other than the deleted conversations uses, with what
/// to tell the person of it.
#[derive(Debug, Clone)]
struct Hold {
    path: PathBuf,
    because: String,
}

async fn holds_of_others(
    state: &AppState,
    deleted: &HashSet<Uuid>,
    attached: &[Attached],
) -> Result<Vec<Hold>, GatewayError> {
    let mut holds: Vec<Hold> = attached
        .iter()
        .map(|folder| Hold {
            path: folder.path.clone(),
            because: format!(
                "the folder “{}” you attached ({}) is inside it or holds it",
                folder.label,
                folder.path.display()
            ),
        })
        .collect();
    let sessions = state
        .storage
        .list_recent_sessions(SessionListing {
            topic_id: None,
            archived: false,
            include_archived: true,
        })
        .await?;
    for activity in sessions {
        let session = activity.session;
        if deleted.contains(&session.id) {
            continue;
        }
        for key in [
            crate::turn::WORKER_PLACEMENT_CWD_METADATA_KEY,
            crate::turn::WORKER_PLACEMENT_AUTHORITY_PATH_METADATA_KEY,
        ] {
            let placed = session
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.get(key))
                .and_then(serde_json::Value::as_str);
            if let Some(path) = placed {
                holds.push(Hold {
                    path: PathBuf::from(path),
                    because: format!(
                        "another session ({}) was given {path} to work in",
                        session.id
                    ),
                });
            }
        }
    }
    for stored in state.storage.every_remembered_answer().await? {
        let QuestionSubject::Location { path, .. } = &stored.answer.subject else {
            continue;
        };
        if matches!(stored.answer.remembered_for, RememberedFor::Session { session_id } if deleted.contains(&session_id))
        {
            continue;
        }
        holds.push(Hold {
            path: PathBuf::from(path),
            because: format!("you allowed other sessions to use {path}"),
        });
    }
    Ok(holds)
}

/// Remove `folder`, or say why it is left. Blocking.
fn remove_one(data_root: &Path, folder: &Path, holds: &[Hold]) -> Result<(), String> {
    if let Some(place) = crate::tool::workspace::led_elsewhere_under(data_root, folder) {
        return Err(format!(
            "a link has been put in its place, which leads to {}",
            place.display()
        ));
    }
    // Compared as the places they are, since an attached folder may have
    // been given by a path through a link.
    let resolved = folder
        .canonicalize()
        .map_err(|error| format!("it could not be read ({error})"))?;
    for hold in holds {
        let held = hold
            .path
            .canonicalize()
            .unwrap_or_else(|_| hold.path.clone());
        if held.starts_with(&resolved) || resolved.starts_with(&held) {
            return Err(hold.because.clone());
        }
    }
    if let Some(mounted) = mounted_inside(&resolved) {
        return Err(format!(
            "something is mounted in it, at {}",
            mounted.display()
        ));
    }
    // A link inside is removed as a link, and never followed.
    std::fs::remove_dir_all(&resolved).map_err(|error| format!("it could not be removed ({error})"))
}

/// The first place at or inside `folder` where something is mounted. What
/// is mounted there is not the conversation's, whoever mounted it.
#[cfg(unix)]
fn mounted_inside(folder: &Path) -> Option<PathBuf> {
    // The kernel's own list names a folder bound from the same filesystem
    // too. Its device is the folder's, so no look at devices tells it, and
    // removing the folder would empty the place it was bound from.
    #[cfg(target_os = "linux")]
    if let Ok(mounts) = std::fs::read_to_string("/proc/self/mountinfo") {
        return mounted_in(&mounts, folder);
    }
    on_another_device(folder)
}

/// The first mount point at or inside `folder` in `mounts`, which is in the
/// form of Linux's `/proc/<pid>/mountinfo`: one mount to a line, its mount
/// point the fifth field, with a space, tab, newline or backslash in it
/// written as a backslash and three octal digits.
#[cfg(target_os = "linux")]
fn mounted_in(mounts: &str, folder: &Path) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    mounts
        .lines()
        .filter_map(|line| line.split(' ').nth(4))
        .map(|written| {
            let written = written.as_bytes();
            let mut point = Vec::with_capacity(written.len());
            let mut at = 0;
            while at < written.len() {
                let escaped = (written[at] == b'\\')
                    .then(|| written.get(at + 1..at + 4))
                    .flatten()
                    .and_then(|digits| std::str::from_utf8(digits).ok())
                    .and_then(|digits| u8::from_str_radix(digits, 8).ok());
                match escaped {
                    Some(byte) => {
                        point.push(byte);
                        at += 4;
                    }
                    None => {
                        point.push(written[at]);
                        at += 1;
                    }
                }
            }
            PathBuf::from(std::ffi::OsString::from_vec(point))
        })
        .find(|point| point.starts_with(folder))
}

/// The first folder inside `folder` that is on another filesystem than it:
/// what can be told of mounts where the kernel's list cannot be read.
#[cfg(unix)]
fn on_another_device(folder: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let device = folder.symlink_metadata().ok()?.dev();
    let mut pending = vec![folder.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(metadata) = entry.path().symlink_metadata() else {
                continue;
            };
            if !metadata.is_dir() {
                continue;
            }
            if metadata.dev() != device {
                return Some(entry.path());
            }
            pending.push(entry.path());
        }
    }
    None
}

#[cfg(not(unix))]
fn mounted_inside(_: &Path) -> Option<PathBuf> {
    None
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    // Two lines of the kernel's list: the root, and a folder bound into a
    // session's folder from the same filesystem, in a path with a space.
    const MOUNTS: &str = "\
        24 1 259:2 / / rw,relatime shared:1 - btrfs /dev/nvme0n1p2 rw\n\
        91 24 259:2 /home/sam/club\\040site /data/scratch/general/sessions/one/club\\040site rw,relatime shared:1 - btrfs /dev/nvme0n1p2 rw\n";

    #[test]
    fn a_folder_bound_into_a_sessions_folder_is_found_though_its_device_is_the_same() {
        assert_eq!(
            mounted_in(MOUNTS, Path::new("/data/scratch/general/sessions/one")),
            Some(PathBuf::from(
                "/data/scratch/general/sessions/one/club site"
            ))
        );
    }

    #[test]
    fn a_mount_on_the_folder_itself_is_found() {
        assert_eq!(
            mounted_in(
                MOUNTS,
                Path::new("/data/scratch/general/sessions/one/club site")
            ),
            Some(PathBuf::from(
                "/data/scratch/general/sessions/one/club site"
            ))
        );
    }

    #[test]
    fn a_mount_beside_the_folder_or_above_it_is_not_one_in_it() {
        // `one` is not inside `on`, and the root is above both.
        assert_eq!(
            mounted_in(MOUNTS, Path::new("/data/scratch/general/sessions/on")),
            None
        );
        assert_eq!(
            mounted_in(MOUNTS, Path::new("/data/scratch/general/sessions/two")),
            None
        );
    }
}
