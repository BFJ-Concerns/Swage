//! What a run may use: the one rule that answers, for a run and a thing,
//! whether the run has it, can take it by naming it, has to ask for it or
//! cannot have it.
//!
//! [`RunAccess`] is an account of a run at one moment and
//! [`RunAccess::standing`] is the rule. Whatever opens something to a run
//! asks it: the sandbox policy, the file tools, the dispatcher's gate, the
//! browser, a plugin's process, a program that runs the turn for a model.
//! None of them compares the person's setting, a grant or a list itself.
//!
//! An account is made from the record each time it is needed (the gateway's
//! `TurnAccess::now`), so an answer given or a workspace detached while a run
//! goes on is in the next one. It holds four things about the run and one
//! about where it came from:
//!
//! - `preset`, how freely it runs, as the person chose;
//! - `refused`, what the person ruled out, which nothing opens, whatever the
//!   preset;
//! - `asks`, what waits for the person's yes;
//! - what it was given: `workspaces` and `held` from the record, and `own`,
//!   which belongs to this run alone and ends with it;
//! - `handed_on`, the account of the run that handed it its work.
//!
//! Work an agent hands to a helper, a schedule or another conversation
//! carries [`RunAccess::hand_on`] with it, and the run that does the work
//! has the smaller of the two at every question.
//!
//! [`NEEDS`] is how a call names what it lacks: the same parameter on every
//! tool that takes one, read by [`take_needs`].

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use swage_core::ToolError;
use swage_protocol::client::{
    permission::PermissionPreset,
    question::LocationAccess,
    resource::{Resource, ResourceItem, Standing},
};

use crate::filesystem_authority::{FilesystemAuthority, LocationDecision, WorkspacePathAccess};
use crate::tool::Tool;

/// What one run may use, at the moment it was asked.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunAccess {
    pub preset: PermissionPreset,
    /// What the person ruled out. A tool is named here as in the deny list,
    /// by its name or by a pattern of names. A folder here is ruled out for
    /// reading and writing alike, whichever its name says.
    #[serde(default)]
    pub refused: Vec<Resource>,
    /// What waits for the person's yes. Having a folder around one that is
    /// here does not open it.
    #[serde(default)]
    pub asks: Vec<Resource>,
    /// The private places, whether or not they wait for a yes: having a
    /// folder around one does not open it, so it is always had by its own
    /// name.
    #[serde(default)]
    pub apart: Vec<Resource>,
    /// The folders attached to the conversation. One the person attached for
    /// reading alone is ruled out for writing, whatever else is held.
    #[serde(default)]
    pub workspaces: Vec<WorkspacePathAccess>,
    /// What an answer the person gave earlier allows.
    #[serde(default)]
    pub held: Vec<Resource>,
    /// What belongs to this run alone: the folders made for it, and what it
    /// took or was allowed since it began. The limits it was handed do not
    /// reach these, since what it took passed them and a yes given to this
    /// run is newer than they are.
    #[serde(default)]
    pub own: Vec<Resource>,
    /// When this was handed on ([`Self::hand_on`]), where it was. A yes the
    /// person gave after that is newer than the limits here, and reaches the
    /// work all the same: whoever does the work holds it as its `own`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handed_on_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Whether the person's list of logins could not be read. What they
    /// decided about each is then unknown, so the run has none.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub logins_unread: bool,
    /// What the run that handed on this work could use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handed_on: Option<Box<RunAccess>>,
}

impl RunAccess {
    /// How the run stands towards `asked`. A folder is named by the absolute
    /// path it resolves to.
    pub fn standing(&self, asked: &Resource) -> Standing {
        if self.rules_out(asked) {
            return Standing::CannotHave;
        }
        if self.opened_by(&self.own, &[], asked) {
            return Standing::Has;
        }
        let given = self.standing_as_given(asked);
        // The other run's limits only ever narrow, and a thing it could have
        // taken by naming it is not one it was kept from.
        match &self.handed_on {
            Some(other) if !available(other.standing(asked)) => given.max(other.standing(asked)),
            _ => given,
        }
    }

    /// Whether `asked` is on the list of what waits for the person's yes,
    /// here or in the limits handed to the run, and no yes it has opens it.
    /// For a thing a run may use without it being given, as a stored login
    /// is on its own site; whatever has to be given is [`Self::standing`]'s.
    pub fn waits_for_a_yes(&self, asked: &Resource) -> bool {
        let listed = self.preset != PermissionPreset::Unrestricted
            && self.asks.iter().any(|listed| listed.covers(asked))
            && !self.opened_by(&self.held, &[], asked)
            && !self.opened_by(&self.own, &[], asked);
        listed
            || self
                .handed_on
                .as_ref()
                .is_some_and(|other| other.waits_for_a_yes(asked))
    }

    /// What to keep with work this run hands on, as one account however many
    /// hands the work has been through.
    pub fn hand_on(&self) -> Self {
        let mut account = Self {
            held: self.held.iter().chain(&self.own).cloned().collect(),
            own: Vec::new(),
            handed_on: None,
            handed_on_at: None,
            ..self.clone()
        };
        if let Some(other) = &self.handed_on {
            account = account.within(&other.hand_on());
            // What this run was allowed past those limits, it had.
            account.held.extend(self.own.iter().cloned());
        }
        account.handed_on_at = Some(chrono::Utc::now());
        account
    }

    /// The folders open to the run with the access given, in the order they
    /// were given.
    pub fn open_folders(&self, access: LocationAccess) -> Vec<Resource> {
        let given =
            self.workspaces
                .iter()
                .filter_map(|workspace| workspace.path.to_str())
                .chain(self.held.iter().chain(&self.own).filter_map(
                    |resource| match &resource.item {
                        ResourceItem::Folder { path, .. } if resource.machine.is_none() => {
                            Some(path.as_str())
                        }
                        _ => None,
                    },
                ));
        let mut open = Vec::new();
        for path in given {
            let folder = Resource::folder(path, access);
            if !open.contains(&folder) && self.standing(&folder) == Standing::Has {
                open.push(folder);
            }
        }
        open
    }

    /// The standing the preset and the run's own grants give, before what it
    /// was handed is looked at.
    fn standing_as_given(&self, asked: &Resource) -> Standing {
        if self.opened_by(&self.held, &self.workspaces, asked) {
            return Standing::Has;
        }
        let waits = self.asks.iter().any(|listed| listed.covers(asked));
        match (self.preset, waits) {
            (PermissionPreset::Unrestricted, _)
            | (PermissionPreset::UnrestrictedButAsks, false) => Standing::Has,
            (PermissionPreset::TakesWhatItNeeds, false) => Standing::CanTake,
            (PermissionPreset::TakesWhatItNeeds | PermissionPreset::UnrestrictedButAsks, true)
            | (PermissionPreset::Workspace, _) => Standing::MustAsk,
            (PermissionPreset::ReadOnly, _) => Standing::CannotHave,
        }
    }

    fn rules_out(&self, asked: &Resource) -> bool {
        match &asked.item {
            ResourceItem::Folder { path, access } if asked.machine.is_none() => {
                (*access == LocationAccess::Write && !self.preset.allows_changes())
                    || folders(&self.refused)
                        .iter()
                        .any(|(refused, _)| Path::new(path).starts_with(refused))
                    || matches!(
                        self.folder_authority(&[], &self.workspaces, &[])
                            .resolve(Path::new(path), *access),
                        LocationDecision::ReadOnlyWorkspace(_)
                    )
            }
            ResourceItem::Tool { name } => self.refused.iter().any(|refused| {
                refused.machine == asked.machine
                    && matches!(&refused.item, ResourceItem::Tool { name: pattern }
                        if crate::permission::denies_name(std::slice::from_ref(pattern), name, |_| false))
            }),
            // A name that has not been looked up is no login.
            ResourceItem::Login { id, .. } if id.is_none() || self.logins_unread => true,
            _ => self.refused.iter().any(|refused| refused.covers(asked)),
        }
    }

    /// Whether `grants` and `workspaces` between them open `asked`.
    fn opened_by(
        &self,
        grants: &[Resource],
        workspaces: &[WorkspacePathAccess],
        asked: &Resource,
    ) -> bool {
        let (ResourceItem::Folder { path, access }, None) = (&asked.item, &asked.machine) else {
            return grants.iter().any(|grant| grant.covers(asked));
        };
        let mut private = folders(&self.asks);
        private.extend(folders(&self.apart));
        let private: Vec<PathBuf> = private.into_iter().map(|(path, _)| path).collect();
        let grants = folders(grants);
        matches!(
            self.folder_authority(&grants, workspaces, &private)
                .resolve(Path::new(path), *access),
            LocationDecision::Granted(_)
        )
    }

    fn folder_authority<'a>(
        &self,
        remembered: &'a [(PathBuf, LocationAccess)],
        attachments: &'a [WorkspacePathAccess],
        masked_paths: &'a [PathBuf],
    ) -> FilesystemAuthority<'a> {
        FilesystemAuthority {
            writable_roots: &[],
            attachments,
            remembered,
            masked_paths,
        }
    }

    /// One account, with nothing handed on in either, that allows what both
    /// `self` and `other` do and nothing more.
    fn within(self, other: &Self) -> Self {
        let mut held = Vec::new();
        let mut workspaces = Vec::new();
        for (from, against) in [(&self, other), (other, &self)] {
            let allowed = |resource: &Resource| available(against.standing(resource));
            held.extend(from.held.iter().filter(|held| allowed(held)).cloned());
            for workspace in &from.workspaces {
                let text = workspace.path.to_str();
                let open =
                    |access| text.is_some_and(|path| allowed(&Resource::folder(path, access)));
                if workspace.is_trusted
                    && workspace.can_write
                    && !open(LocationAccess::Write)
                    && open(LocationAccess::Read)
                {
                    held.extend(text.map(|path| Resource::folder(path, LocationAccess::Read)));
                }
                // One attached for reading still rules writing out where it
                // opens nothing.
                workspaces.push(WorkspacePathAccess {
                    is_trusted: workspace.is_trusted
                        && (open(LocationAccess::Write)
                            || (!workspace.can_write && open(LocationAccess::Read))),
                    ..workspace.clone()
                });
            }
        }
        let preset = if other.preset.is_narrower_than(self.preset) {
            other.preset
        } else {
            self.preset
        };
        let both = |mine: Vec<Resource>, theirs: &[Resource]| {
            let mut all = mine;
            for resource in theirs {
                if !all.contains(resource) {
                    all.push(resource.clone());
                }
            }
            all
        };
        Self {
            preset,
            refused: both(self.refused, &other.refused),
            asks: both(self.asks, &other.asks),
            apart: both(self.apart, &other.apart),
            workspaces,
            held,
            own: Vec::new(),
            logins_unread: self.logins_unread || other.logins_unread,
            handed_on: None,
            handed_on_at: None,
        }
    }
}

/// Whether a run has a thing or needs only to name it.
fn available(standing: Standing) -> bool {
    standing <= Standing::CanTake
}

/// The folders of this machine among `resources`.
fn folders(resources: &[Resource]) -> Vec<(PathBuf, LocationAccess)> {
    resources
        .iter()
        .filter(|resource| resource.machine.is_none())
        .filter_map(|resource| match &resource.item {
            ResourceItem::Folder { path, access } => Some((PathBuf::from(path), *access)),
            _ => None,
        })
        .collect()
}

/// The call parameter in which an agent names what the call needs and the
/// run may lack, each by its name (`Resource`).
pub const NEEDS: &str = "needs";

/// The result field that carries a `ResourceRefusal`, and the whole of an
/// error that is one.
// Data alone so far. What a sentence beside it would say: that Swage, and
// not the machine, stopped the call; what each standing and reason means the
// agent does next.
pub const REFUSED: &str = "refused";

/// Beside [`REFUSED`], where something the call lacked waits for the person's
/// yes: what the agent does meanwhile, in words.
pub const WAITING: &str = "waiting";

/// What a model is told of [`NEEDS`], once for every tool that takes it. It
/// names the kinds of thing the gateway's `TurnAccess::settle` opens, so a
/// kind added there is added here.
const NEEDS_DESCRIPTION: &str = "What this call uses that you do not have yet, each by its name. \
     Swage settles all of them before anything runs. One you can take is yours once named. One \
     that waits for the person's yes is put to them, and the call waits for the answer. If any is \
     refused, nothing runs, and `refused` in the error says which and why. A folder, or a login you \
     can take, stays yours until your turn ends. A login that waits for the person's yes may be \
     yours for this call alone, so name it in every call that uses it. The person is asked \
     again only where you no longer have it.\n\n\
     `folder:PATH` is an existing folder and what is in it, to read and change, and \
     `folder.read:PATH` is the same to read only. `login:NAME` is a stored login that a program in \
     this call fetches. Name only what the call uses, and the narrowest folder that serves. \
     Nothing can be named for a call that runs on another device.";

/// The schema of [`NEEDS`], for a tool to put among its parameters.
pub fn needs_schema() -> Value {
    json!({
        "type": "array",
        "items": { "type": "string" },
        "description": NEEDS_DESCRIPTION
    })
}

/// Whether a call of `tool` names what it needs in [`NEEDS`]. A plugin's
/// tool may have a parameter of that name that means something else.
pub fn names_needs(tool: &dyn Tool) -> bool {
    tool.parameters()["properties"].get(NEEDS) == Some(&needs_schema())
}

/// Take [`NEEDS`] out of `params`, so that no tool sees it, and read what it
/// names.
pub fn take_needs(tool: &dyn Tool, params: &mut Value) -> Result<Vec<Resource>, ToolError> {
    if params.get(NEEDS).is_none() || !names_needs(tool) {
        return Ok(Vec::new());
    }
    let Some(needs) = params
        .as_object_mut()
        .and_then(|params| params.remove(NEEDS))
    else {
        return Ok(Vec::new());
    };
    let invalid = |message: String| ToolError::InvalidParameters {
        name: tool.name().to_owned(),
        message,
    };
    serde_json::from_value::<Vec<String>>(needs)
        .map_err(|_| invalid(format!("`{NEEDS}` is a list of names")))?
        .iter()
        .map(|name| {
            name.parse::<Resource>()
                .map_err(|error| invalid(error.to_string()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use Standing::{CanTake, CannotHave, Has, MustAsk};

    /// The thing `name` names. A login stands for the stored one of its name.
    fn named(name: &str) -> Resource {
        let mut resource: Resource = name.parse().unwrap();
        if let ResourceItem::Login { name, id } = &mut resource.item {
            let letters = name.bytes().fold(0, |sum, byte| sum + u128::from(byte));
            *id = Some(uuid::Uuid::from_u128(letters));
        }
        resource
    }

    fn all(names: &[&str]) -> Vec<Resource> {
        names.iter().map(|name| named(name)).collect()
    }

    /// A tool with the parameter `needs`, declared as given.
    struct Taking(Value);

    #[async_trait::async_trait]
    impl Tool for Taking {
        fn name(&self) -> &str {
            "taking"
        }
        fn description(&self) -> &str {
            "takes needs"
        }
        fn effect(&self, _: &Value) -> crate::session_policy::CallEffect {
            crate::session_policy::CallEffect::Run
        }
        fn parameters(&self) -> Value {
            json!({"type": "object", "properties": {(NEEDS): self.0}})
        }
        async fn execute(
            &self,
            _: Value,
            _: &dyn crate::context::ToolContext,
        ) -> Result<Value, ToolError> {
            Ok(Value::Null)
        }
    }

    fn attached(path: &str, can_write: bool) -> WorkspacePathAccess {
        WorkspacePathAccess {
            path: path.into(),
            is_trusted: true,
            can_read: true,
            can_write,
        }
    }

    fn run(preset: PermissionPreset) -> RunAccess {
        RunAccess {
            preset,
            refused: all(&["tool:page_*", "login:Bank", "folder:/srv/diary"]),
            asks: all(&["administrator", "folder:/home/me/.ssh"]),
            apart: all(&["folder:/home/me/.keys"]),
            workspaces: vec![attached("/work", true), attached("/work/reference", false)],
            held: all(&["folder.read:/srv/data"]),
            own: all(&["folder:/scratch"]),
            handed_on: None,
            handed_on_at: None,
            logins_unread: false,
        }
    }

    #[test]
    fn each_way_of_running_answers_for_what_is_free_and_what_waits() {
        for (preset, free, waits) in [
            (PermissionPreset::Workspace, MustAsk, MustAsk),
            (PermissionPreset::TakesWhatItNeeds, CanTake, MustAsk),
            (PermissionPreset::UnrestrictedButAsks, Has, MustAsk),
            (PermissionPreset::Unrestricted, Has, Has),
        ] {
            let run = run(preset);
            for name in ["folder:/srv/notes", "folder:/srv/data", "login:Mail"] {
                assert_eq!(run.standing(&named(name)), free, "{preset:?}: {name}");
            }
            for name in ["administrator", "folder.read:/home/me/.ssh/keys"] {
                assert_eq!(run.standing(&named(name)), waits, "{preset:?}: {name}");
            }
            for name in [
                "folder:/work/src",
                "folder.read:/srv/data",
                "folder:/scratch",
            ] {
                assert_eq!(run.standing(&named(name)), Has, "{preset:?}: {name}");
            }
        }
    }

    #[test]
    fn a_login_waits_where_it_is_listed_and_no_yes_opens_it() {
        let mail = named("login:Mail");
        let mut strict = run(PermissionPreset::Workspace);
        assert!(!strict.waits_for_a_yes(&mail), "it is on no list");
        strict.asks.push(mail.clone());
        assert!(strict.waits_for_a_yes(&mail));

        let handed_to = RunAccess {
            handed_on: Some(Box::new(strict.hand_on())),
            ..run(PermissionPreset::Workspace)
        };
        assert!(handed_to.waits_for_a_yes(&mail), "handed on with the work");

        let mut free = strict.clone();
        free.preset = PermissionPreset::Unrestricted;
        assert!(!free.waits_for_a_yes(&mail));
        strict.held.push(mail.clone());
        assert!(!strict.waits_for_a_yes(&mail), "the person allowed it");
    }

    #[test]
    fn what_the_person_ruled_out_holds_however_freely_the_run_runs() {
        for preset in [PermissionPreset::Workspace, PermissionPreset::Unrestricted] {
            let mut run = run(preset);
            run.own.extend(all(&["folder:/", "tool:page_act"]));
            for name in [
                "tool:page_act",
                "login:Bank",
                "folder:/work/reference/a",
                "folder.read:/srv/diary/2026",
            ] {
                assert_eq!(run.standing(&named(name)), CannotHave, "{preset:?}: {name}");
            }
            assert_eq!(run.standing(&named("folder.read:/work/reference/a")), Has);
        }
    }

    #[test]
    fn no_login_is_given_while_they_cannot_be_read_and_none_goes_by_its_name_alone() {
        let mut free = run(PermissionPreset::Unrestricted);
        let nameless = Resource::here(ResourceItem::Login {
            name: "Mail".into(),
            id: None,
        });
        free.own.push(nameless.clone());
        assert_eq!(free.standing(&nameless), CannotHave);
        assert_eq!(free.standing(&named("login:Mail")), Has);
        free.logins_unread = true;
        assert_eq!(free.standing(&named("login:Mail")), CannotHave);
        assert_eq!(free.standing(&named("folder:/srv/notes")), Has);

        // Nor to work handed on by a run they could not be read for.
        let child = RunAccess {
            preset: PermissionPreset::Unrestricted,
            handed_on: Some(Box::new(free.hand_on())),
            ..RunAccess::default()
        };
        assert_eq!(child.standing(&named("login:Mail")), CannotHave);
    }

    #[test]
    fn a_folder_around_a_private_place_does_not_open_it() {
        let mut run = run(PermissionPreset::TakesWhatItNeeds);
        run.own.extend(all(&["folder:/home/me"]));
        assert_eq!(run.standing(&named("folder:/home/me/notes")), Has);
        assert_eq!(run.standing(&named("folder:/home/me/.ssh")), MustAsk);
        run.own.extend(all(&["folder:/home/me/.ssh"]));
        assert_eq!(run.standing(&named("folder:/home/me/.ssh")), Has);
        // One the person took off the list needs only to be named.
        assert_eq!(run.standing(&named("folder:/home/me/.keys")), CanTake);
    }

    #[test]
    fn work_handed_on_never_has_more_than_the_run_that_handed_it() {
        let strict = run(PermissionPreset::Workspace);
        let free = RunAccess {
            preset: PermissionPreset::Unrestricted,
            workspaces: vec![attached("/project", true)],
            own: all(&["folder:/child-scratch"]),
            ..RunAccess::default()
        };
        let child = RunAccess {
            handed_on: Some(Box::new(strict.hand_on())),
            ..free.clone()
        };
        // Its own folder is its own; everything else is as the strict run's.
        assert_eq!(child.standing(&named("folder:/child-scratch")), Has);
        assert_eq!(child.standing(&named("folder:/work")), Has);
        assert_eq!(child.standing(&named("folder:/srv/notes")), MustAsk);
        assert_eq!(child.standing(&named("folder:/project")), MustAsk);
        assert_eq!(child.standing(&named("login:Bank")), CannotHave);
        assert_eq!(
            child.open_folders(LocationAccess::Write),
            all(&["folder:/child-scratch"])
        );

        // A yes given to the child itself is the child's.
        let mut allowed = child.clone();
        allowed.own.extend(all(&["folder:/srv/notes"]));
        assert_eq!(allowed.standing(&named("folder:/srv/notes")), Has);

        // Through a second pair of hands the limits are the same ones, and
        // the account does not grow with the chain.
        let handed = child.hand_on();
        assert_eq!(handed.preset, PermissionPreset::Workspace);
        assert!(handed.handed_on.is_none());
        let grandchild = RunAccess {
            handed_on: Some(Box::new(handed)),
            ..free
        };
        for name in ["folder:/srv/notes", "folder:/project", "administrator"] {
            assert_eq!(grandchild.standing(&named(name)), MustAsk, "{name}");
        }
        assert_eq!(grandchild.standing(&named("folder:/work")), Has);
        assert_eq!(
            grandchild.standing(&named("folder:/work/reference")),
            CannotHave
        );
    }

    #[test]
    fn a_strict_run_gains_nothing_from_a_freer_one() {
        let mut free = run(PermissionPreset::Unrestricted);
        free.own.extend(all(&["folder:/srv/notes"]));
        let child = RunAccess {
            handed_on: Some(Box::new(free.hand_on())),
            ..RunAccess::default()
        };
        assert_eq!(child.standing(&named("folder:/srv/notes")), MustAsk);
        assert_eq!(child.standing(&named("tool:page_act")), CannotHave);
    }

    #[test]
    fn what_a_call_needs_is_taken_out_of_its_parameters() {
        let shell = Taking(needs_schema());
        let mut params = json!({"command": "ls", "needs": ["folder:/srv/notes"]});
        assert_eq!(
            take_needs(&shell, &mut params).unwrap(),
            all(&["folder:/srv/notes"])
        );
        assert_eq!(params, json!({"command": "ls"}));
        assert_eq!(take_needs(&shell, &mut params).unwrap(), []);
        for needs in [json!("folder:/srv/notes"), json!(["/srv/notes"])] {
            assert!(matches!(
                take_needs(&shell, &mut json!({ "needs": needs })),
                Err(ToolError::InvalidParameters { .. })
            ));
        }
        // Another tool's own parameter of that name is left to it.
        let mut theirs = json!({"needs": "sugar"});
        let other = Taking(json!({"type": "string"}));
        assert_eq!(take_needs(&other, &mut theirs).unwrap(), []);
        assert_eq!(theirs, json!({"needs": "sugar"}));
    }
}
