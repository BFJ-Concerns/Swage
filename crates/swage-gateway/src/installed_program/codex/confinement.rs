//! What Codex may do by itself in a turn, as the settings its thread is
//! opened under.
//!
//! Codex runs commands and applies patches without a call the turn could
//! judge, so what the session allows is put to it in its own terms: which of
//! its actions exist, where its sandbox lets them reach, and which it asks
//! about first. Each is a projection of something the turn already has: the
//! reach of the session's own commands, and the review a call of the
//! session's tool would meet.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde_json::{Map, Value, json};
use swage_agent::{AgentError, HostedTurn};
use swage_core::ToolError;
use swage_sandbox::{CommandPlacement, SandboxConfig, constructed_environment};
use swage_tool::dispatch::ToolDispatcher;

use super::super::requests::{COMMAND_TOOL, EDIT_TOOL, WRITE_TOOL};
use super::whole_machine;
#[cfg(doc)]
use crate::turn::TurnAccess;

/// Requests for leave come to the turn, which asks the person. Codex's own
/// default for some accounts has a model of its choosing answer them.
pub(super) const APPROVALS_REVIEWER: &str = "user";

/// The name of the permission profile a session's thread runs under.
pub(super) const PROFILE: &str = "session";

/// How the session stands on one of Codex's own actions, judged as a call of
/// the tool of the session it amounts to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stance {
    Refused,
    Asks,
    Allowed,
}

impl Stance {
    /// `waits` says whether the tool waits for a yes though the session was
    /// given it ([`TurnAccess::granted_tool_waits`]).
    fn on(tool: &str, dispatcher: &ToolDispatcher, waits: impl Fn(&str) -> bool) -> Self {
        if !dispatcher.offered_tools().contains(tool) {
            return Self::Refused;
        }
        match dispatcher.standing_of_action(tool, &json!({}), true) {
            Ok(()) if waits(tool) => Self::Asks,
            Ok(()) => Self::Allowed,
            Err(ToolError::RequiresApproval { .. }) => Self::Asks,
            Err(_) => Self::Refused,
        }
    }
}

/// What Codex's own actions may do in a turn.
pub(super) struct Confinement {
    /// Which of its actions Codex asks about: every one, or only those that
    /// would leave its sandbox.
    pub(super) approval_policy: &'static str,
    /// The settings its thread is opened under. A thread keeps the ones it
    /// started with while Codex has it loaded.
    pub(super) config: Value,
    /// Whether it runs commands, which act within `places` without a request.
    /// A patch is applied so only where they may write.
    runs_commands: bool,
    /// The tools of the session the person is asked nothing about.
    allowed: BTreeSet<&'static str>,
    /// Those of them whose actions Codex may carry out with no request.
    unasked: BTreeSet<&'static str>,
    /// Whether its commands have the network.
    network: bool,
    /// How far each place is open to it at most: `config` says less of some.
    places: BTreeMap<PathBuf, Access>,
    /// How far each place is open to the session, whose own judgement gives
    /// Codex more than `places` does.
    session: BTreeMap<PathBuf, Access>,
    /// The folders Codex was given to write in since it started, which it
    /// keeps, and what was open less far inside them then.
    given: Mutex<BTreeMap<PathBuf, Access>>,
}

impl Confinement {
    /// `reach` is what the session's commands may reach on this machine, or
    /// none where they run on another: Codex works on this one alone, so
    /// none of its own actions is then the session's to allow. `waits` is as
    /// for [`Stance::on`].
    pub(super) fn of(
        turn: &HostedTurn,
        reach: Option<&SandboxConfig>,
        waits: impl Fn(&str) -> bool,
    ) -> Result<Self, AgentError> {
        let stance = |tool| {
            turn.dispatcher()
                .filter(|_| reach.is_some())
                .map_or(Stance::Refused, |dispatcher| {
                    Stance::on(tool, dispatcher, &waits)
                })
        };
        let command = stance(COMMAND_TOOL);
        let patches = [stance(EDIT_TOOL), stance(WRITE_TOOL)];
        // Codex asks about every command and patch, or only about what its
        // sandbox would refuse: it cannot be told to ask about one and not
        // the other. So where the session asks about any of its actions
        // Codex asks about all, and what the session has no question about
        // is answered without one.
        let asks_first = command == Stance::Asks || patches.contains(&Stance::Asks);
        // Without those questions a patch inside the writable places is
        // applied unasked. Where the session does not allow that, nothing is
        // writable: every patch then comes to be judged, and a command that
        // has to write asks for leave.
        let writes = command != Stance::Refused
            && (asks_first || patches.iter().all(|patch| *patch == Stance::Allowed));
        let runs_commands = command != Stance::Refused;
        let allowed: BTreeSet<_> = [COMMAND_TOOL, EDIT_TOOL, WRITE_TOOL]
            .into_iter()
            .filter(|tool| stance(tool) == Stance::Allowed)
            .collect();
        // Some commands it never asks about, whatever it is told.
        let mut unasked = allowed.clone();
        unasked.retain(|tool| *tool == COMMAND_TOOL || (writes && !asks_first));
        let places = places_open(reach, writes);
        // Codex cannot keep a command with the network from one address on
        // it, and the gateway takes a request from this machine as the
        // person's. So its commands have the network only where the session's
        // may reach the gateway too.
        let network =
            reach.is_some_and(|reach| reach.host_network && reach.refused_ports.is_empty());
        let config = json!({
            "default_permissions": PROFILE,
            "permissions": { PROFILE: {
                "filesystem": filesystem(&places)?,
                "network": { "enabled": network },
            }},
            "features": {
                "shell_tool": runs_commands,
                // Reads any file the sandbox shows, as a command does,
                // without asking.
                "view_image": command == Stance::Allowed,
                // What an account or a plugin adds to Codex's tools, which
                // the session's grants say nothing about.
                "apps": false,
                "plugins": false,
                // How its model names a folder that it lacks, for one command
                // and for the rest of the turn (`requests`).
                "exec_permission_approvals": runs_commands,
                "request_permissions_tool": runs_commands,
            },
            // Codex would warn of the last two in every conversation.
            "suppress_unstable_features_warning": true,
            // The session's own search tool answers to its grants.
            "web_search": "disabled",
            "shell_environment_policy": {
                "inherit": "all",
                "ignore_default_excludes": true,
                "include_only": command_variables(),
            },
        });
        Ok(Self {
            approval_policy: if runs_commands && asks_first {
                "untrusted"
            } else {
                "on-request"
            },
            config,
            runs_commands,
            allowed,
            unasked,
            network,
            places,
            session: reach.map(places_of).unwrap_or_default(),
            given: Mutex::default(),
        })
    }

    /// Whether a command may write in `path` as Codex's sandbox started.
    pub(super) fn may_write(&self, path: &Path) -> bool {
        access(&self.places, path) == Access::Write
    }

    /// Whether `path` is hidden from commands, which nothing Codex is given
    /// while its turn runs can undo.
    pub(super) fn hides(&self, path: &Path) -> bool {
        access(&self.places, path) == Access::Hidden
    }

    /// Whether `now` closes to Codex anything that this leaves open to it: a
    /// place, one it was given since among them, the network, or an action it
    /// carries out with no request, about which the person is now asked.
    pub(super) fn opens_more_than(&self, now: &Self) -> bool {
        self.runs_commands
            && (!self.unasked.is_subset(&now.allowed)
                || (self.network && !now.network)
                || self
                    .places
                    .keys()
                    .chain(now.places.keys())
                    .any(|place| access(&self.places, place) > access(&now.places, place))
                || self.gave_more_than(&now.session))
    }

    /// Note that Codex is given `folders` to write in, of which the session
    /// may write by `reach` in some. The others are open to one action alone,
    /// on the person's yes to it, and are not Codex's to keep.
    pub(super) fn give(&self, folders: &[PathBuf], reach: &SandboxConfig) {
        let session = places_of(reach);
        let mut more = BTreeMap::new();
        for folder in folders {
            if access(&session, folder) != Access::Write {
                continue;
            }
            more.insert(folder.to_owned(), Access::Write);
            more.extend(
                session
                    .iter()
                    .filter(|(place, _)| place.starts_with(folder))
                    .map(|(place, access)| (place.clone(), *access)),
            );
        }
        self.given().extend(more);
    }

    /// The places in `folder` that `reach` opens less far than writing, of
    /// which Codex knows nothing: given the folder alone, it would write there.
    pub(super) fn untold_in(&self, folder: &Path, reach: &SandboxConfig) -> Vec<(PathBuf, Access)> {
        // Of two things Codex is told of one place, hiding it stands before
        // writing there, and that before reading alone.
        let mut told = self.places.clone();
        let given = self.given().clone();
        for (place, access) in given.into_iter().chain([(folder.into(), Access::Write)]) {
            let said = told.entry(place).or_insert(access);
            if *said != Access::Hidden {
                *said = if access == Access::Hidden {
                    access
                } else {
                    access.max(*said)
                };
            }
        }
        places_of(reach)
            .into_iter()
            .filter(|(place, _)| place != folder && place.starts_with(folder))
            .filter(|(place, open)| access(&told, place) > *open)
            .collect()
    }

    /// Whether `reach` closes any place that Codex was given since it started.
    pub(super) fn gave_more_than_opens(&self, reach: &SandboxConfig) -> bool {
        self.gave_more_than(&places_of(reach))
    }

    fn gave_more_than(&self, session: &BTreeMap<PathBuf, Access>) -> bool {
        let given = self.given();
        let inside = |place: &&PathBuf| place.ancestors().any(|around| given.contains_key(around));
        given
            .keys()
            .chain(session.keys().filter(inside))
            .any(|place| access(&given, place) > access(session, place))
    }

    fn given(&self) -> MutexGuard<'_, BTreeMap<PathBuf, Access>> {
        self.given.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The variables a command of the session is given, by name. Codex is
/// started with the gateway's environment, keys and tokens included, and
/// passes on only these.
fn command_variables() -> Vec<String> {
    constructed_environment(CommandPlacement::Sandboxed)
        .into_iter()
        .filter_map(|(name, _)| name.into_string().ok())
        .collect()
}

/// How far a place is open, from the least.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Access {
    Hidden,
    Read,
    Write,
}

impl Access {
    /// As a profile says it.
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Hidden => "deny",
            Self::Read => "read",
            Self::Write => "write",
        }
    }
}

/// The places `reach` says something about, each with its access. The
/// deepest place holding a path decides for it, and at one place a write
/// grant wins over a mask and a read-only grant over both, as in the
/// session's own sandbox.
fn places_of(reach: &SandboxConfig) -> BTreeMap<PathBuf, Access> {
    let paths = |paths| <[PathBuf]>::iter(paths).cloned();
    let mut places = BTreeMap::new();
    places.extend(paths(&reach.masked_paths).map(|path| (path, Access::Hidden)));
    places.extend(paths(&reach.write_paths).map(|path| (path, Access::Write)));
    places.extend(paths(&reach.read_only_paths).map(|path| (path, Access::Read)));
    // The session's commands see another file in its place, which Codex
    // cannot show.
    places.extend(
        reach
            .substituted_files
            .iter()
            .map(|file| (file.path.clone(), Access::Hidden)),
    );
    places
}

/// How far `path` is open: as the deepest of `places` holding it says, and
/// readable where none does, as in the session's own sandbox.
fn access(places: &BTreeMap<PathBuf, Access>, path: &Path) -> Access {
    path.ancestors()
        .find_map(|place| places.get(place).copied())
        .unwrap_or(Access::Read)
}

/// The places `reach` says something about, writable only where `writes`
/// allows it too.
fn places_open(reach: Option<&SandboxConfig>, writes: bool) -> BTreeMap<PathBuf, Access> {
    let most = if writes { Access::Write } else { Access::Read };
    let mut places = reach.map(places_of).unwrap_or_default();
    for access in places.values_mut() {
        *access = (*access).min(most);
    }
    places
}

/// The places Codex's sandbox is told of, which open no more to it than
/// `places` does and in some ways less. Its sandbox does not start where one
/// hidden place is named inside another, or a single file is named as
/// writable. Inside a hidden place it opens nothing but a writable folder,
/// so what the session may only read there Codex does not see.
fn places_told(places: &BTreeMap<PathBuf, Access>) -> impl Iterator<Item = (&Path, Access)> {
    let mut told = BTreeMap::new();
    // A place comes before those inside it.
    for (path, access) in places {
        let access = match access {
            // Codex asks before it changes the file.
            Access::Write if path.is_file() => Access::Read,
            access => *access,
        };
        let around = path.ancestors().skip(1).find_map(|around| told.get(around));
        if access == Access::Write || around != Some(&Access::Hidden) {
            told.insert(path.as_path(), access);
        }
    }
    told.into_iter()
}

/// The profile's filesystem: everything readable, but for what `places` says.
fn filesystem(places: &BTreeMap<PathBuf, Access>) -> Result<Value, AgentError> {
    let (root, places) = whole_machine::told(places);
    let mut filesystem = Map::from_iter([(":root".to_owned(), json!(root.name()))]);
    for (path, access) in places_told(&places) {
        let path = path.to_str().ok_or_else(|| {
            AgentError::InvalidConfig(format!(
                "Codex cannot be told what the session may do in {}, whose name is not valid text",
                path.display()
            ))
        })?;
        filesystem.insert(path.to_owned(), json!(access.name()));
    }
    Ok(filesystem.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_place_closed_since_is_told_from_one_opened() {
        use Access::{Hidden, Read, Write};
        let under = |places: &[(&str, Access)], runs_commands| Confinement {
            approval_policy: "on-request",
            config: Value::Null,
            runs_commands,
            allowed: BTreeSet::new(),
            unasked: BTreeSet::new(),
            network: false,
            places: places
                .iter()
                .map(|(place, access)| (PathBuf::from(place), *access))
                .collect(),
            session: BTreeMap::new(),
            given: Mutex::default(),
        };
        let started = [
            ("/work", Write),
            ("/work/kept", Read),
            ("/home/keys", Hidden),
        ];
        for (now, closes) in [
            (&started[..], false),
            // Opened wider, and said another way.
            (&[("/work", Write), ("/more", Write)], false),
            (
                &[("/work", Write), ("/work/src", Write), ("/work/kept", Read)],
                false,
            ),
            // The folder, a part of it, and a place that could be read.
            (&[("/work", Read)], true),
            (&[], true),
            (&[("/work", Write), ("/work/src", Read)], true),
            (&[("/work", Write), ("/etc/private", Hidden)], true),
        ] {
            assert_eq!(
                under(&started, true).opens_more_than(&under(now, true)),
                closes
            );
            assert!(!under(&started, false).opens_more_than(&under(now, false)));
        }
    }

    /// What Codex is given on the way is held to what the session has, since
    /// a command that has to ask is told of no place it may write.
    #[test]
    fn a_folder_given_since_and_closed_again_is_told_from_one_still_open() {
        let reach = |writes: &[&str], reads: &[&str]| SandboxConfig {
            write_paths: writes.iter().map(PathBuf::from).collect(),
            read_only_paths: reads.iter().map(PathBuf::from).collect(),
            ..SandboxConfig::builder()
                .working_directory("/work")
                .build()
                .unwrap()
        };
        let under = |reach: &SandboxConfig| Confinement {
            approval_policy: "untrusted",
            config: Value::Null,
            runs_commands: true,
            allowed: BTreeSet::new(),
            unasked: BTreeSet::new(),
            network: false,
            places: places_open(Some(reach), false),
            session: places_of(reach),
            given: Mutex::default(),
        };
        let started = under(&reach(&["/work"], &[]));
        let notes = [PathBuf::from("/notes")];
        let untold = |reach: &SandboxConfig| {
            let untold = started.untold_in(&notes[0], reach);
            assert!(untold.iter().all(|(_, access)| *access == Access::Read));
            untold
                .into_iter()
                .map(|(place, _)| place)
                .collect::<Vec<_>>()
        };
        let whole = reach(&["/work", "/notes"], &["/work/kept"]);
        assert!(untold(&whole).is_empty());
        let but_one = reach(&["/work", "/notes"], &["/notes/kept"]);
        assert_eq!(untold(&but_one), [PathBuf::from("/notes/kept")]);
        started.give(&notes, &reach(&["/work"], &["/notes"]));
        assert!(!started.gave_more_than_opens(&reach(&["/work"], &["/notes"])));
        started.give(&notes, &but_one);
        assert!(
            untold(&but_one).is_empty(),
            "it was told as it was given it"
        );
        for (writes, reads, closes) in [
            (&["/work", "/notes"][..], &["/notes/kept"][..], false),
            (
                &["/work", "/notes", "/more"],
                &["/notes/kept", "/etc/x"],
                false,
            ),
            (&["/work", "/notes"], &[], false),
            (&["/work"], &["/notes/kept"], true),
            (&["/work", "/notes"], &["/notes"], true),
            (&["/work", "/notes"], &["/notes/kept", "/notes/new"], true),
        ] {
            let now = reach(writes, reads);
            assert_eq!(
                started.gave_more_than_opens(&now),
                closes,
                "{writes:?} {reads:?}"
            );
            assert_eq!(started.opens_more_than(&under(&now)), closes);
        }
    }
}
