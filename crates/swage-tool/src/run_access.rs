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
//! - `preset`, how freely it runs, and `asks_before_changes`, whether what
//!   it would change waits for a yes, as the person chose;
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

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use swage_core::ToolError;
use swage_protocol::client::{
    permission::PermissionPreset,
    question::{LocationAccess, QuestionSubject},
    resource::{RefusedBecause, Resource, ResourceItem, ResourceRefusal, Standing},
    settings::SandboxNetwork,
};

use uuid::Uuid;

use crate::filesystem_authority::{FilesystemAuthority, LocationDecision, WorkspacePathAccess};
use crate::question::QuestionError;
use crate::tool::Tool;

/// What one run may use, at the moment it was asked.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunAccess {
    /// The agents whose work this is: the run's own, or in an account kept
    /// with work handed on, each it came through. The person can shut an
    /// agent out of a login after the work was handed on.
    #[serde(default)]
    pub agents: Vec<String>,
    pub preset: PermissionPreset,
    /// Whether writing outside the run's own folders waits for the person's
    /// yes to this run, whatever it was given before.
    #[serde(default)]
    pub asks_before_changes: bool,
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
    /// The tools the run was given that the person reviews each call of,
    /// which are in `asks` too. A tool that is in `asks` and not here was
    /// never given.
    #[serde(default)]
    pub reviewed: Vec<Resource>,
    /// What belongs to this run alone: the folders made for it, and what it
    /// took or was allowed since it began. The limits it was handed do not
    /// reach these, since what it took passed them and a yes given to this
    /// run is newer than they are.
    #[serde(default)]
    pub own: Vec<Resource>,
    /// The answers the person gave the run about one act of a tool, a skill or
    /// a secret, which name no resource.
    #[serde(default)]
    pub answers: Vec<QuestionSubject>,
    /// The person's home folder. Being given it for writing is being given
    /// what programs keep there ([`programs_keep`]): the folders the person
    /// keeps their own things in are each asked for by name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home: Option<PathBuf>,
    /// The network the run's commands have.
    #[serde(default)]
    pub network: SandboxNetwork,
    /// Whether the run's commands go on without the sandbox where it cannot
    /// be started.
    #[serde(default)]
    pub runs_degraded: bool,
    /// Whether the person's list of logins could not be read. What they
    /// decided about each is then unknown, so the run has none.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub logins_unread: bool,
    /// In an account kept with work handed on, how often the person had marked
    /// each login as one to be asked about first, by its id. A mark made since
    /// ends whatever the account held of the login.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub login_marks: BTreeMap<Uuid, u32>,
    /// When this was handed on ([`Self::hand_on`]), where it was. A yes the
    /// person gave after that is newer than the limits here, and reaches the
    /// work all the same: whoever does the work holds it as its `own`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handed_on_at: Option<chrono::DateTime<chrono::Utc>>,
    /// The schedule whose run these limits hold, where they hold one's. The
    /// person's yes to a schedule is for all its runs, so it reaches this one
    /// whether it was given before the limits were handed on or after. Work
    /// the run hands on is held to what the run had.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<Uuid>,
    /// The remembered answers this run could use when it handed on work.
    /// Work kept for later, and each worker of a saved workflow, checks that
    /// they still stand and apply to it as it starts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub earlier_answers: Vec<Uuid>,
    /// What remains open without any answers. A worker can go on to
    /// save work for later, so this distinction travels with the work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub independent: Option<Box<Grants>>,
    /// What the run that handed on this work could use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handed_on: Option<Box<RunAccess>>,
}

/// The grants that can change when an answer opens something in
/// either side of a handover. One flat set however many hands it passes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grants {
    held: Vec<Resource>,
    reviewed: Vec<Resource>,
    workspaces: Vec<WorkspacePathAccess>,
    answers: Vec<QuestionSubject>,
}

impl RunAccess {
    /// Keep separately what the work had before applying any answers.
    pub fn keep_independent(&mut self, base: Self) {
        self.independent = (base.held != self.held
            || base.reviewed != self.reviewed
            || base.workspaces != self.workspaces
            || base.answers != self.answers)
            .then(|| {
                Box::new(Grants {
                    held: base.held,
                    reviewed: base.reviewed,
                    workspaces: base.workspaces,
                    answers: base.answers,
                })
            });
    }

    /// Leave only what the work had without the person's answers.
    pub fn without_answers(mut self) -> Self {
        if let Some(base) = self.independent.take() {
            self.held = base.held;
            self.reviewed = base.reviewed;
            self.workspaces = base.workspaces;
            self.answers = base.answers;
        }
        self
    }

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
        let Some(other) = &self.handed_on else {
            return given;
        };
        let given_here = self.opened_by(&self.held, &self.workspaces, asked) || self.reviews(asked);
        // The other run's limits only ever narrow. What it had only to name
        // it was not kept from: this run names it too, unless it was given it
        // outright.
        match other.standing(asked) {
            Standing::CanTake if given_here => given,
            // It was out of the other run's reach only because nobody had
            // given it, and somebody gave it to this one: the person is asked
            // whether that covers this work.
            Standing::CannotHave if !other.rules_out(asked) && given_here => {
                given.max(Standing::MustAsk)
            }
            theirs => given.max(theirs),
        }
    }

    /// Whether being given `folder` to write in opens only part of it: the
    /// home folder, whose other folders are each asked for by name.
    pub fn opens_only_part_of(&self, folder: &Path) -> bool {
        self.home.as_deref() == Some(folder)
            || (self.handed_on.as_ref()).is_some_and(|by| by.opens_only_part_of(folder))
    }

    /// How the run stands towards `folder` and everything in it. The home
    /// folder stands as it does where nobody gave it: being given it opens
    /// part of it.
    fn standing_throughout(&self, folder: &Resource) -> Standing {
        match &folder.item {
            ResourceItem::Folder {
                path,
                access: LocationAccess::Write,
            } if self.opens_only_part_of(Path::new(path)) => self.less(folder).standing(folder),
            _ => self.standing(folder),
        }
    }

    /// This account had nobody given `resource`, by that name.
    fn less(&self, resource: &Resource) -> Self {
        let mut account = self.clone();
        account.held.retain(|held| held != resource);
        account.own.retain(|own| own != resource);
        account.handed_on = (self.handed_on.as_ref()).map(|by| Box::new(by.less(resource)));
        account
    }

    /// Whether `asked` was given to the run or taken by it, rather than had
    /// only because of how freely it runs.
    pub fn was_given(&self, asked: &Resource) -> bool {
        self.opened_by(&self.own, &[], asked) || self.opened_by(&self.held, &self.workspaces, asked)
    }

    /// Whether `tool` is one the run was given that the person reviews each
    /// call of.
    pub fn reviews(&self, tool: &Resource) -> bool {
        self.reviewed.contains(tool)
    }

    /// The account of a run that is asked about nothing: whatever waits for a
    /// yes in this one is had by naming it, and what it was given it has.
    pub fn asking_nothing(mut self) -> Self {
        self.asks.clear();
        self.held.append(&mut self.reviewed);
        if self.preset == PermissionPreset::Workspace {
            self.preset = PermissionPreset::TakesWhatItNeeds;
        }
        self
    }

    /// What to keep with work this run hands on, as one account however many
    /// hands the work has been through. It can be written down: a folder
    /// whose path is not text has no name to be asked for by, so it is left
    /// out.
    pub fn hand_on(&self) -> Self {
        let mut account = Self {
            held: self.held.iter().chain(&self.own).cloned().collect(),
            own: Vec::new(),
            handed_on: None,
            handed_on_at: None,
            schedule: None,
            ..self.clone()
        };
        account
            .workspaces
            .retain(|workspace| workspace.path.to_str().is_some());
        if let Some(other) = &self.handed_on {
            account = account.within(&other.hand_on());
            // What this run was allowed past those limits, it had.
            once(&mut account.held, self.own.iter().cloned());
        }
        account.handed_on_at = Some(chrono::Utc::now());
        account
    }

    /// Whether `asked` is on the list of what waits for the person's yes,
    /// here or in the limits handed to the run, and no yes it has opens it.
    /// For a thing a run may use without it being given, as a stored login
    /// is on its own site; whatever has to be given is [`Self::standing`]'s.
    pub fn waits_for_a_yes(&self, asked: &Resource) -> bool {
        let listed = self.preset != PermissionPreset::Unrestricted
            && self.lists(asked)
            && !self.opened_by(&self.held, &[], asked)
            && !self.opened_by(&self.own, &[], asked);
        listed
            || self
                .handed_on
                .as_ref()
                .is_some_and(|other| other.waits_for_a_yes(asked))
    }

    /// Whether `asked` waits for the person's yes only because it is on their
    /// list: off it, the run would have the thing or could take it.
    pub fn waits_only_as_listed(&self, asked: &Resource) -> bool {
        self.standing(asked) == Standing::MustAsk
            && self.without_the_list().standing(asked) < Standing::MustAsk
    }

    /// Whether `asked` waits for the person's yes only because the run asks
    /// before it changes anything: were it not to, it would have the thing.
    pub fn waits_only_as_a_change(&self, asked: &Resource) -> bool {
        self.standing(asked) == Standing::MustAsk
            && self.not_holding_changes().standing(asked) == Standing::Has
    }

    fn not_holding_changes(&self) -> Self {
        let mut account = self.clone();
        account.asks_before_changes = false;
        account.handed_on = (self.handed_on.as_ref()).map(|by| Box::new(by.not_holding_changes()));
        account
    }

    /// Whether nothing at `path` is kept from the run: neither the folder or
    /// file, to write in, nor a local service that listens there. Whoever
    /// uncovers a path a policy hides asks this, since the policy does not
    /// say which of the two it was hidden as.
    pub fn has_all_at(&self, path: &Path) -> bool {
        path.to_str().is_some_and(|path| {
            let folder = Resource::folder(path, LocationAccess::Write);
            let service = Resource::here(ResourceItem::LocalService { path: path.into() });
            [folder, service]
                .iter()
                .all(|thing| self.standing(thing) == Standing::Has)
        })
    }

    /// This account without the patterns of sites it was given. Commands may
    /// be given one, and the browser opens only a site named in full.
    pub fn without_site_patterns(&self) -> Self {
        let named_in_full = |held: &Resource| !matches!(&held.item, ResourceItem::Site { host } if host.starts_with("*."));
        let mut account = self.clone();
        account.held.retain(named_in_full);
        account.own.retain(named_in_full);
        account.handed_on =
            (self.handed_on.as_ref()).map(|by| Box::new(by.without_site_patterns()));
        account
    }

    /// This account with nothing on the person's list, here or in the limits
    /// handed to the run.
    fn without_the_list(&self) -> Self {
        let mut account = self.clone();
        account.asks.clear();
        account.handed_on = (self.handed_on.as_ref()).map(|by| Box::new(by.without_the_list()));
        account
    }

    /// The folders the person has wait for their yes one by one, by name,
    /// where the private places wait together. Those of the run that handed
    /// on the work are among them.
    pub fn listed_folders(&self) -> Vec<&Path> {
        let mut listed = self
            .handed_on
            .as_deref()
            .map(Self::listed_folders)
            .unwrap_or_default();
        for resource in &self.asks {
            if let (ResourceItem::Folder { path, .. }, None) = (&resource.item, &resource.machine)
                && !self.apart.contains(resource)
                && !listed.contains(&Path::new(path))
            {
                listed.push(Path::new(path));
            }
        }
        listed
    }

    /// The local services of this machine on the person's list, here or in
    /// the limits handed to the run.
    pub fn listed_services(&self) -> Vec<Resource> {
        let mut listed = (self.handed_on.as_deref())
            .map(Self::listed_services)
            .unwrap_or_default();
        let services = (self.asks.iter()).filter(|listed| {
            listed.machine.is_none() && matches!(listed.item, ResourceItem::LocalService { .. })
        });
        once(&mut listed, services.cloned());
        listed
    }

    /// The sites that wait for the person's yes, here or in the limits
    /// handed to the run.
    pub fn waiting_sites(&self) -> Vec<Resource> {
        let mut sites = (self.handed_on.as_deref())
            .map(Self::waiting_sites)
            .unwrap_or_default();
        if self.preset != PermissionPreset::Unrestricted {
            let listed = (self.asks.iter())
                .filter(|listed| matches!(listed.item, ResourceItem::Site { .. }));
            once(&mut sites, listed.cloned());
        }
        sites
    }

    /// Whether `asked` is among what waits for the person's yes.
    pub fn lists(&self, asked: &Resource) -> bool {
        self.asks
            .iter()
            .any(|listed| listed.lists(asked) || service_among(listed, asked).is_some())
    }

    /// Whether what the run would change waits for a yes, by its own person's
    /// choice or by that of the run that handed it its work.
    pub fn holds_changes(&self) -> bool {
        self.asks_before_changes || self.handed_on.as_ref().is_some_and(|by| by.holds_changes())
    }

    /// The folders open to the run with the access given: those it was given,
    /// in that order, then those the run that handed on its work had.
    pub fn open_folders(&self, access: LocationAccess) -> Vec<Resource> {
        let mut open = Vec::new();
        for account in std::iter::once(self).chain(self.handed_on.as_deref()) {
            for path in account.named_folders() {
                let folder = Resource::folder(path, access);
                if !open.contains(&folder) && self.standing(&folder) == Standing::Has {
                    open.push(folder);
                }
            }
        }
        open
    }

    /// The local services of this machine open to the run: those it was given
    /// or took, then those the run that handed on its work had.
    pub fn open_services(&self) -> Vec<PathBuf> {
        let mut open = Vec::new();
        for account in std::iter::once(self).chain(self.handed_on.as_deref()) {
            for service in account.held.iter().chain(&account.own) {
                if let (ResourceItem::LocalService { path }, None) =
                    (&service.item, &service.machine)
                    && !open.contains(&PathBuf::from(path))
                    && self.standing(service) == Standing::Has
                {
                    open.push(path.into());
                }
            }
        }
        open
    }

    /// Whether the run needs no question for `subject`, an act that names no
    /// resource: the person answered it for the run, or is asked about nothing.
    pub fn was_answered(&self, subject: &QuestionSubject) -> bool {
        !self.asks_a_person() || self.answers.iter().any(|answer| answer.covers(subject))
    }

    /// Whether anything the run may use waits for the person's yes.
    pub fn asks_a_person(&self) -> bool {
        self.holds_changes()
            || match self.preset {
                PermissionPreset::Workspace => true,
                PermissionPreset::TakesWhatItNeeds | PermissionPreset::UnrestrictedButAsks => {
                    !self.asks.is_empty()
                }
                PermissionPreset::Unrestricted => false,
            }
    }

    /// Every folder of this machine the account names as given.
    fn named_folders(&self) -> impl Iterator<Item = &str> {
        self.workspaces
            .iter()
            .filter_map(|workspace| workspace.path.to_str())
            .chain(
                self.held
                    .iter()
                    .chain(&self.own)
                    .filter_map(|resource| match &resource.item {
                        ResourceItem::Folder { path, .. } if resource.machine.is_none() => {
                            Some(path.as_str())
                        }
                        _ => None,
                    }),
            )
    }

    /// The standing the person's choice and the run's own grants give, before
    /// what it was handed is looked at.
    fn standing_as_given(&self, asked: &Resource) -> Standing {
        let writes = matches!(
            asked.item,
            ResourceItem::Folder {
                access: LocationAccess::Write,
                ..
            }
        );
        if self.asks_before_changes && writes {
            return Standing::MustAsk;
        }
        if self.opened_by(&self.held, &self.workspaces, asked) {
            return Standing::Has;
        }
        let waits = self.lists(asked);
        // A private place that waits for nobody is still out of a command's
        // sight until the run names it.
        let apart = matches!(
            &asked.item,
            ResourceItem::Folder { path, .. } if asked.machine.is_none()
                && folders(&self.apart).iter().any(|(place, _)| Path::new(path).starts_with(place))
        );
        // A command reads the whole machine but the private places, so a run
        // that takes what it needs has nothing to name to read a folder.
        let to_read = matches!(
            &asked.item,
            ResourceItem::Folder { access: LocationAccess::Read, .. } if asked.machine.is_none()
        );
        match (self.preset, waits) {
            (PermissionPreset::Unrestricted, _) => Standing::Has,
            (PermissionPreset::TakesWhatItNeeds | PermissionPreset::UnrestrictedButAsks, false)
                if apart =>
            {
                Standing::CanTake
            }
            (PermissionPreset::UnrestrictedButAsks, false) => Standing::Has,
            (PermissionPreset::TakesWhatItNeeds, false) if to_read => Standing::Has,
            (PermissionPreset::TakesWhatItNeeds, false) => Standing::CanTake,
            (PermissionPreset::TakesWhatItNeeds | PermissionPreset::UnrestrictedButAsks, true)
            | (PermissionPreset::Workspace, _) => Standing::MustAsk,
        }
    }

    fn rules_out(&self, asked: &Resource) -> bool {
        match &asked.item {
            ResourceItem::Folder { path, access } if asked.machine.is_none() => {
                folders(&self.refused)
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
                        if crate::permission::denies_name(std::slice::from_ref(pattern), name, |_, _| false))
            }),
            // A name that has not been looked up is no login.
            ResourceItem::Login { id, .. } if id.is_none() || self.logins_unread => true,
            ResourceItem::AdministratorCommand { call } if call.login_id.is_some() && self.logins_unread => true,
            _ => self.refused.iter().any(|refused| refused.lists(asked)),
        }
    }

    /// Whether `grant` covers `asked` in this run's access view.
    ///
    /// Changes to limits never cover one another — each needs its own yes.
    /// Folders, sites, and local services honour separate restrictions in
    /// `asks` and `apart` so an answer for a parent folder never silently
    /// covers a separately restricted child folder.
    pub fn subject_covers(&self, grant: &QuestionSubject, asked: &QuestionSubject) -> bool {
        if matches!(grant, QuestionSubject::Resource { resource } if resource.is_the_limits())
            || matches!(asked, QuestionSubject::Resource { resource } if resource.is_the_limits())
        {
            return false;
        }
        if let (Some(grant_resource), Some(asked_resource)) = (grant.resource(), asked.resource()) {
            return grant.covers(asked) && self.opened_by(&[grant_resource], &[], &asked_resource);
        }
        grant.covers(asked)
    }

    /// Whether `grants` and `workspaces` between them open `asked`.
    fn opened_by(
        &self,
        grants: &[Resource],
        workspaces: &[WorkspacePathAccess],
        asked: &Resource,
    ) -> bool {
        let (ResourceItem::Folder { path, access }, None) = (&asked.item, &asked.machine) else {
            // As with a folder, one around a service that waits for a yes
            // does not open it, nor does a pattern of sites one that waits.
            let waiting: Vec<&str> = self
                .asks
                .iter()
                .chain(&self.apart)
                .filter_map(|listed| service_among(listed, asked))
                .collect();
            let sites = || {
                (self.asks.iter()).filter(|listed| {
                    matches!(listed.item, ResourceItem::Site { .. }) && listed.covers(asked)
                })
            };
            return grants.iter().any(|grant| {
                grant.covers(asked)
                    && sites().all(|listed| listed.covers(grant))
                    && waiting.iter().all(|listed| match &grant.item {
                        ResourceItem::LocalService { path } => Path::new(path).starts_with(listed),
                        _ => true,
                    })
            });
        };
        let mut private = folders(&self.asks);
        private.extend(folders(&self.apart));
        let private: Vec<PathBuf> = private.into_iter().map(|(path, _)| path).collect();
        let mut grants = folders(grants);
        if *access == LocationAccess::Write
            && let Some(home) = &self.home
            && !programs_keep(home, Path::new(path))
        {
            grants.retain(|(granted, _)| granted != home);
        }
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

    /// One account that allows what both `self` and `other` do and nothing
    /// more. Each is an account as [`Self::hand_on`] makes it.
    pub fn within(self, other: &Self) -> Self {
        let mut held = Vec::new();
        let mut reviewed = Vec::new();
        let mut workspaces = Vec::new();
        for (from, against) in [(&self, other), (other, &self)] {
            for tool in &from.reviewed {
                let both = against.reviews(tool) || available(against.standing(tool));
                once(&mut reviewed, both.then(|| tool.clone()));
            }
            let allowed = |resource: &Resource| available(against.standing(resource));
            let open_to_both = from.held.iter().filter_map(|held| {
                // One the other may not write, it may still read.
                let read = match &held.item {
                    ResourceItem::Folder { path, .. } => Resource {
                        machine: held.machine.clone(),
                        ..Resource::folder(path, LocationAccess::Read)
                    },
                    _ => held.clone(),
                };
                [held.clone(), read].into_iter().find(|open| allowed(open))
            });
            once(&mut held, open_to_both);
            for workspace in &from.workspaces {
                let text = workspace.path.to_str();
                let open =
                    |access| text.is_some_and(|path| allowed(&Resource::folder(path, access)));
                // Attached to write in, it opens everything in it.
                let whole = text.is_some_and(|path| {
                    let writes = Resource::folder(path, LocationAccess::Write);
                    available(against.standing_throughout(&writes))
                });
                if workspace.is_trusted && workspace.can_write && !whole {
                    let part = [LocationAccess::Write, LocationAccess::Read]
                        .into_iter()
                        .find(|access| open(*access));
                    once(
                        &mut held,
                        part.and_then(|access| text.map(|path| Resource::folder(path, access))),
                    );
                }
                // One attached for reading still rules writing out where it
                // opens nothing.
                let within_both = WorkspacePathAccess {
                    is_trusted: workspace.is_trusted
                        && (whole || (!workspace.can_write && open(LocationAccess::Read))),
                    ..workspace.clone()
                };
                once(&mut workspaces, [within_both]);
            }
        }
        let preset = if other.preset.is_narrower_than(self.preset) {
            other.preset
        } else {
            self.preset
        };
        let mut answers = Vec::new();
        let given = self.answers.iter().chain(&other.answers);
        let by_both = given.filter(|one| self.was_answered(one) && other.was_answered(one));
        once(&mut answers, by_both.cloned());
        // Of two counts the lower is of the older yes, which any mark since ends.
        let mut login_marks = self.login_marks;
        for (login, marks) in &other.login_marks {
            login_marks
                .entry(*login)
                .and_modify(|counted| *counted = (*counted).min(*marks))
                .or_insert(*marks);
        }
        fn both<T: Clone + PartialEq>(mine: Vec<T>, theirs: &[T]) -> Vec<T> {
            let mut all = mine;
            once(&mut all, theirs.iter().cloned());
            all
        }
        Self {
            preset,
            asks_before_changes: self.asks_before_changes || other.asks_before_changes,
            refused: both(self.refused, &other.refused),
            asks: both(self.asks, &other.asks),
            apart: both(self.apart, &other.apart),
            workspaces,
            held,
            reviewed,
            own: Vec::new(),
            answers,
            home: self.home.or_else(|| other.home.clone()),
            network: self.network.narrower(other.network),
            runs_degraded: self.runs_degraded && other.runs_degraded,
            logins_unread: self.logins_unread || other.logins_unread,
            agents: both(self.agents, &other.agents),
            login_marks,
            earlier_answers: {
                let mut had_by_both = self.earlier_answers;
                had_by_both.retain(|id| other.earlier_answers.contains(id));
                had_by_both
            },
            independent: None,
            handed_on: None,
            // A yes is newer than both once it is newer than the later.
            handed_on_at: self.handed_on_at.max(other.handed_on_at),
            schedule: None,
        }
    }
}

/// Add each of `more` to `all` that it does not have. Work can be handed on
/// again and again, and its account must not grow each time.
fn once<T: PartialEq>(all: &mut Vec<T>, more: impl IntoIterator<Item = T>) {
    for one in more {
        if !all.contains(&one) {
            all.push(one);
        }
    }
}

/// Whether `folder` is one that being given the home folder opens for
/// writing: the home itself, whose files a program may keep its settings in,
/// and the folders in it whose names start with a dot.
pub fn programs_keep(home: &Path, folder: &Path) -> bool {
    folder.strip_prefix(home).is_ok_and(|below| {
        below
            .components()
            .next()
            .is_none_or(|first| first.as_os_str().as_encoded_bytes().starts_with(b"."))
    })
}

/// The path of what `listed` says waits for a yes, where `asked` is a local
/// service that is it, is inside it or holds it. A service in a private
/// folder waits as the folder does.
pub fn service_among<'a>(listed: &'a Resource, asked: &Resource) -> Option<&'a str> {
    let ResourceItem::LocalService { path: asked_path } = &asked.item else {
        return None;
    };
    let (ResourceItem::LocalService { path } | ResourceItem::Folder { path, .. }) = &listed.item
    else {
        return None;
    };
    let (asked_path, listed_path) = (Path::new(asked_path), Path::new(path));
    (listed.machine == asked.machine
        && (asked_path.starts_with(listed_path) || listed_path.starts_with(asked_path)))
    .then_some(path)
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
pub const REFUSED: &str = "refused";

/// The field beside [`REFUSED`] that says in words what the refusal means and
/// what the agent does next ([`about_refused`]).
pub const ABOUT_REFUSED: &str = "about_refused";

/// What the agent reads beside `refusal`. `ran` says whether a command ran
/// and was stopped at something, or none of the call ran.
///
/// The names stay in the data: the words speak of what is marked with a
/// standing or a reason, and only of the marks this refusal has. A reason
/// says more than the standing it comes with, so it is the one spoken of.
pub fn about_refused(refusal: &ResourceRefusal, ran: bool) -> String {
    let name_it = match &refusal.name_in {
        Some(parameter) => format!("make the call again with its `name` in `{parameter}`"),
        None => format!(
            "put its `name` in `{NEEDS}` on a call of a tool that has that parameter, such as \
             `shell`, and then make this call again"
        ),
    };
    let mut said = vec![
        match (ran, refusal.lacks.is_empty()) {
            (false, _) => {
                "Swage did not run this call, because you do not have what `lacks` names. Nothing \
                 is wrong with the machine."
            }
            (true, false) => {
                "Swage kept this command from what `lacks` names, which you do not have. Nothing \
                 is wrong with the machine, even where the output blames it, as \"Read-only file \
                 system\" does."
            }
            (true, true) => {
                "Swage kept this command from writing in a folder you do not have, and the output \
                 does not say which. Nothing is wrong with the machine: the file system is \
                 read-only to the command alone. Find out where it was writing. If that is where \
                 the work belongs, run it again with `folder:` and the folder's path in `needs`."
            }
        }
        .to_owned(),
    ];
    if !refusal.open.is_empty() {
        said.push("If something in `open`, which you have already, would do, use that.".to_owned());
    }
    for lacked in &refusal.lacks {
        let next = match (lacked.because, lacked.standing) {
            (Some(RefusedBecause::Declined), _) => {
                "The person was asked for what is marked `declined` and said no. Do not ask again \
                 or reach it another way. Do what does not need it, and tell them what that \
                 leaves undone."
                    .to_owned()
            }
            (Some(RefusedBecause::Unanswered), _) => {
                "The person was asked for what is marked `unanswered`, and the question closed \
                 before they answered. Do what does not need it, and say in your reply what still \
                 needs their yes."
                    .to_owned()
            }
            (Some(RefusedBecause::NobodyToAsk), _) => {
                "What is marked `nobody_to_ask` waits for the person's yes, and nobody attends \
                 this turn to give it. Do what does not need it, and say in your reply what you \
                 left undone and what it needed, so that they can allow it."
                    .to_owned()
            }
            (Some(RefusedBecause::Waiting), _) => QuestionError::Waiting.to_string(),
            (Some(RefusedBecause::NotFound), _) => {
                "There is nothing here by the name marked `not_found`, so check it. A folder named \
                 for a command has to exist already: to make a new one, name the nearest folder \
                 above it that does."
                    .to_owned()
            }
            (Some(RefusedBecause::NotOffered), _) => {
                "What is marked `not_offered` cannot be had by naming it in this call. Name the \
                 specific folder, tool, login, site or local service the work needs. For \
                 `administrator`, use `administrator_command` on Linux or macOS if available. \
                 If you cannot get what you need, say what you left undone and why."
                    .to_owned()
            }
            (None, Standing::CanTake) => format!(
                "What is marked `can_take` is yours as soon as you name it, with nobody asked. If \
                 it is what you meant, {name_it}. You then have it for the rest of this turn."
            ),
            (None, Standing::MustAsk) => format!(
                "What is marked `must_ask` waits for the person's yes. If the work needs it, \
                 {name_it}: Swage asks them, and the call waits for the answer."
            ),
            (None, Standing::CannotHave) => {
                "What is marked `cannot_have` is kept from you by the person's settings, and nothing \
                 you name opens it. Do what does not need it, and say in your reply what it was \
                 needed for, since they can change that."
                    .to_owned()
            }
            // A run lacks nothing that it has.
            (None, Standing::Has) => continue,
        };
        if !said.contains(&next) {
            said.push(next);
        }
    }
    said.join(" ")
}

/// How a call names what it needs, written once for every tool that takes
/// [`NEEDS`]. It names the kinds of thing the gateway's `TurnAccess::settle`
/// opens, so a kind added there is added here. Settings and administrator
/// commands have their own tools.
const NEEDS_DESCRIPTION: &str = "What this call needs that you do not have yet, each \
    thing by its name. Name it before you are refused it, where you can tell.\n\
    - `folder:<path>`: write in a folder and everything inside it. `folder.read:<path>`: \
    only read there. The path is absolute or starts with `~/`.\n\
    - `site:<host>`: a website, by its host name alone.\n\
    - `service:<path>`: a local service, by the path of its socket or of a folder of \
    sockets.\n\
    - `tool:<name>`: one of Swage's tools that you were not given, to call afterwards.\n\
    - `login:<name>`: a stored login that a program in this call fetches.\n\
    - `unconfined`: run outside Swage's sandbox, for what cannot work inside it.\n\
    You have the thing at once or, where it waits for the person's yes, as `unconfined` \
    and private folders usually do, Swage asks them and the call waits. It is yours for \
    the rest of this turn, except that `unconfined` is for this call alone, and a login \
    that waits for their yes is named in every call that uses it. If one of them cannot be \
    had, none of the call runs and the error says why, so name only what the work needs: \
    the folder it is in, and not a wider one. Nothing can be named for a call that runs on \
    another device.";

/// The tools that take [`NEEDS`], in the order in which one of those a request
/// lists is given all of [`NEEDS_DESCRIPTION`] to carry. The rest point to it.
const NEEDS_EXPLAINED_BY: [&str; 6] = [
    "shell",
    crate::permission::READ_ONLY_SHELL,
    crate::permission::LISTING_SHELL,
    "python_execute",
    "file_edit",
    "file_write",
];

/// The schema of [`NEEDS`], for a tool to put among its parameters.
pub fn needs_schema() -> Value {
    json!({
        "type": "array",
        "items": { "type": "string" },
        "description": NEEDS_DESCRIPTION,
    })
}

/// Whether a call of `tool` names what it needs in [`NEEDS`]. A plugin's
/// tool may have a parameter of that name that means something else.
pub fn names_needs(tool: &dyn Tool) -> bool {
    tool.parameters()["properties"].get(NEEDS) == Some(&needs_schema())
}

/// Leave what `needs` takes to be read in one of the tools a request lists,
/// where `parameters` belong to another of them, `tool`. It is the same for
/// each, and long.
pub(crate) fn explain_needs_once(
    tool: &dyn Tool,
    parameters: &mut Value,
    listed: impl Fn(&str) -> bool,
) {
    let explained_by = NEEDS_EXPLAINED_BY.into_iter().find(|name| listed(name));
    if let Some(explained_by) = explained_by
        && explained_by != tool.name()
        && names_needs(tool)
    {
        parameters["properties"][NEEDS]["description"] = json!(format!(
            "What this call needs that you do not have yet, each thing by its name, such as \
             `folder:<path>` to write in a folder. `{NEEDS}` of `{explained_by}` gives the names \
             and what naming one does: read it before you name anything."
        ));
    }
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
    let names = serde_json::from_value::<Vec<String>>(needs)
        .map_err(|_| invalid(format!("`{NEEDS}` is a list of names")))?;
    let mut resources = Vec::new();
    for name in names {
        let resource = name
            .parse::<Resource>()
            .map_err(|error| invalid(error.to_string()))?;
        if let ResourceItem::Tool { name } = &resource.item {
            resources.extend(
                crate::operation::keys(name)
                    .into_iter()
                    .map(|key| Resource {
                        machine: resource.machine.clone(),
                        item: ResourceItem::Tool { name: key.into() },
                    }),
            );
        } else {
            resources.push(resource);
        }
    }
    Ok(resources)
}

#[cfg(test)]
mod tests {
    use super::*;
    use Standing::{CanTake, CannotHave, Has, MustAsk};
    use swage_protocol::client::resource::LackedResource;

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
            asks_before_changes: false,
            refused: all(&["tool:page_*", "login:Bank", "folder:/srv/diary"]),
            asks: all(&["administrator", "folder:/home/me/.ssh"]),
            workspaces: vec![attached("/work", true), attached("/work/reference", false)],
            held: all(&["folder.read:/srv/data"]),
            own: all(&["folder:/scratch"]),
            home: Some("/home/me".into()),
            handed_on: None,
            ..RunAccess::default()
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
            for name in [
                "folder:/srv/notes",
                "folder:/srv/data",
                "login:Mail",
                "tool:probe",
            ] {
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
        run.own.extend(all(&["folder:/home"]));
        assert_eq!(run.standing(&named("folder:/home/me/notes")), Has);
        assert_eq!(run.standing(&named("folder:/home/me/.ssh")), MustAsk);
        run.own.extend(all(&["folder:/home/me/.ssh"]));
        assert_eq!(run.standing(&named("folder:/home/me/.ssh")), Has);
    }

    #[test]
    fn being_given_the_home_folder_opens_what_programs_keep_there() {
        let mut run = run(PermissionPreset::TakesWhatItNeeds);
        run.own = all(&["folder:/home/me"]);
        for (name, standing) in [
            ("folder:/home/me", Has),
            ("folder:/home/me/.config/tool", Has),
            ("folder:/home/me/Documents", CanTake),
            ("folder.read:/home/me/Documents", Has),
            ("folder:/home/me/.ssh", MustAsk),
        ] {
            assert_eq!(run.standing(&named(name)), standing, "{name}");
        }
        run.workspaces = vec![attached("/home/me", true)];
        assert_eq!(run.standing(&named("folder:/home/me/Documents")), Has);
    }

    #[test]
    fn a_service_that_waits_is_not_opened_by_the_folder_around_it() {
        let mut run = run(PermissionPreset::TakesWhatItNeeds);
        run.asks = all(&["service:/run/engine.sock", "folder:/run/user/1"]);
        for name in [
            "service:/run",
            "service:/run/engine.sock",
            "service:/run/user/1/bus",
        ] {
            assert_eq!(run.standing(&named(name)), MustAsk, "{name}");
        }
        assert_eq!(run.standing(&named("service:/run/app.sock")), CanTake);
        run.held = all(&["service:/run", "service:/run/user/1"]);
        for (name, standing) in [
            ("service:/run/app.sock", Has),
            ("service:/run/engine.sock", MustAsk),
            ("service:/run/user/1/bus", Has),
        ] {
            assert_eq!(run.standing(&named(name)), standing, "{name}");
        }
    }

    /// A yes to a change opens what the run would have without having to ask
    /// before changes, and nothing else.
    #[test]
    fn a_yes_to_a_change_opens_only_what_waited_as_one() {
        let run = RunAccess {
            asks_before_changes: true,
            held: all(&["folder:/srv/work"]),
            ..RunAccess::default()
        };
        assert!(run.waits_only_as_a_change(&named("folder:/srv/work")));
        assert!(!run.waits_only_as_a_change(&named("folder:/srv/taken-away")));
    }

    #[test]
    fn a_tool_that_no_list_gives_comes_into_reach_by_naming_it() {
        for (preset, by_naming) in [
            (PermissionPreset::Workspace, MustAsk),
            (PermissionPreset::TakesWhatItNeeds, CanTake),
            (PermissionPreset::Unrestricted, Has),
        ] {
            let mut run = run(preset);
            assert_eq!(run.standing(&named("tool:settings")), by_naming);
            run.held.extend(all(&["tool:settings"]));
            assert_eq!(run.standing(&named("tool:settings")), Has);
        }
    }

    /// A tool that waits for a yes was given or it was not, and work handed on
    /// keeps which.
    #[test]
    fn a_tool_whose_calls_are_reviewed_is_given_all_the_same() {
        for name in ["tool:mail", "tool:settings"] {
            let tool = named(name);
            let mut given = run(PermissionPreset::Workspace);
            given.asks.push(tool.clone());
            let lacking = given.clone();
            given.reviewed.push(tool.clone());
            assert_eq!(given.standing(&tool), MustAsk, "{name}");
            assert!(lacking.standing(&tool) >= MustAsk, "{name}");

            let doing = |by: &RunAccess, held: bool| {
                let mut own = given.clone();
                if held {
                    own.asks.retain(|asked| *asked != tool);
                    own.reviewed.clear();
                    own.held.push(tool.clone());
                }
                RunAccess {
                    handed_on: Some(Box::new(by.hand_on())),
                    ..own
                }
            };
            for held in [true, false] {
                // Asked for, and never refused outright.
                assert_eq!(doing(&lacking, held).standing(&tool), MustAsk, "{name}");
                assert!(!doing(&lacking, held).hand_on().reviews(&tool), "{name}");
                assert_eq!(doing(&given, held).standing(&tool), MustAsk, "{name}");
                assert!(doing(&given, held).hand_on().reviews(&tool), "{name}");
            }

            // A run that is asked about nothing has what it was given.
            assert_eq!(given.asking_nothing().standing(&tool), Has, "{name}");
            assert_ne!(lacking.asking_nothing().standing(&tool), Has, "{name}");
        }
    }

    #[test]
    fn asking_before_changes_leaves_reading_alone_and_opens_writing_only_to_a_yes() {
        for preset in [
            PermissionPreset::Workspace,
            PermissionPreset::TakesWhatItNeeds,
            PermissionPreset::Unrestricted,
        ] {
            let mut run = RunAccess {
                asks_before_changes: true,
                held: all(&["folder:/srv/data"]),
                ..run(preset)
            };
            let freely = RunAccess {
                asks_before_changes: false,
                ..run.clone()
            };
            for name in [
                "folder.read:/work",
                "folder.read:/srv/data",
                "folder.read:/srv/notes",
                "folder.read:/srv/diary",
                "login:Mail",
            ] {
                let named = named(name);
                assert_eq!(
                    run.standing(&named),
                    freely.standing(&named),
                    "{preset:?}: {name}"
                );
            }
            for name in ["folder:/work", "folder:/srv/data", "folder:/srv/notes"] {
                assert_eq!(run.standing(&named(name)), MustAsk, "{preset:?}: {name}");
            }
            assert_eq!(
                run.standing(&named("folder:/work/reference")),
                CannotHave,
                "what was given for reading alone is still ruled out"
            );
            assert_eq!(
                run.open_folders(LocationAccess::Write),
                all(&["folder:/scratch"])
            );
            run.own.extend(all(&["folder:/work/src"]));
            assert_eq!(run.standing(&named("folder:/work/src/lib")), Has);
            assert_eq!(run.standing(&named("folder:/work/docs")), MustAsk);
        }
    }

    #[test]
    fn asking_before_changes_goes_with_work_handed_on_from_either_side() {
        let free = run(PermissionPreset::Unrestricted);
        let asking = RunAccess {
            asks_before_changes: true,
            held: all(&["folder:/srv/data"]),
            ..free.clone()
        };
        let given = |by: &RunAccess, to: &RunAccess| RunAccess {
            handed_on: Some(Box::new(by.hand_on())),
            ..to.clone()
        };
        for child in [given(&asking, &free), given(&free, &asking)] {
            assert!(child.holds_changes());
            assert_eq!(child.standing(&named("folder:/work")), MustAsk);
            let handed = child.hand_on();
            assert!(handed.asks_before_changes);
            let grandchild = given(&handed, &free);
            assert_eq!(grandchild.standing(&named("folder:/work")), MustAsk);
            assert_eq!(grandchild.standing(&named("folder.read:/srv/data")), Has);
        }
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
            all(&["folder:/child-scratch", "folder:/work", "folder:/scratch"])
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

    /// The home folder given to one run opens what programs keep there, and
    /// attached to another all of it. Work both had a hand in has the smaller
    /// of the two, whichever comes first and however often it is handed on.
    #[test]
    fn a_home_folder_given_and_one_attached_make_the_smaller_of_the_two() {
        let given = RunAccess {
            held: all(&["folder:/home/me"]),
            ..run(PermissionPreset::Workspace)
        };
        let works_there = RunAccess {
            workspaces: vec![attached("/home/me", true)],
            ..run(PermissionPreset::Workspace)
        };
        let doing = |by: &RunAccess, to: &RunAccess| RunAccess {
            handed_on: Some(Box::new(by.clone())),
            ..to.clone()
        };
        let handed_twice = |by: &RunAccess, to: &RunAccess| {
            let once = doing(&by.hand_on(), to).hand_on();
            doing(&once, to).hand_on()
        };
        let free = run(PermissionPreset::Unrestricted);
        for account in [
            given.hand_on().within(&works_there.hand_on()),
            works_there.hand_on().within(&given.hand_on()),
            handed_twice(&given, &works_there),
            handed_twice(&works_there, &given),
        ] {
            for (name, standing) in [
                ("folder:/home/me", Has),
                ("folder:/home/me/.config/tool", Has),
                ("folder.read:/home/me/Documents", Has),
                ("folder:/home/me/Documents", MustAsk),
            ] {
                assert_eq!(
                    doing(&account, &free).standing(&named(name)),
                    standing,
                    "{name}"
                );
            }
        }
        let both = works_there.hand_on().within(&works_there.hand_on());
        assert_eq!(both.standing(&named("folder:/home/me/Documents")), Has);
        let freely = works_there.hand_on().within(&free.hand_on());
        assert_eq!(freely.standing(&named("folder:/home/me/Documents")), Has);
    }

    #[test]
    fn what_the_handing_run_had_only_to_name_is_named_again() {
        let child = RunAccess {
            preset: PermissionPreset::Unrestricted,
            workspaces: vec![attached("/project", true)],
            handed_on: Some(Box::new(run(PermissionPreset::TakesWhatItNeeds).hand_on())),
            ..RunAccess::default()
        };
        assert_eq!(child.standing(&named("folder:/srv/notes")), CanTake);
        assert_eq!(child.standing(&named("folder:/project")), Has);
        assert_eq!(child.standing(&named("folder:/work")), Has);
        assert_eq!(child.standing(&named("administrator")), MustAsk);
    }

    #[test]
    fn an_account_does_not_grow_as_work_goes_from_hand_to_hand() {
        let mut giver = run(PermissionPreset::Workspace);
        giver.held.extend(all(&["folder:/srv/notes", "tool:mail"]));
        giver.own.extend(all(&["folder:/scratch"]));
        let next = |by: &RunAccess| {
            RunAccess {
                handed_on: Some(Box::new(by.clone())),
                ..giver.clone()
            }
            .hand_on()
        };
        let second = next(&giver.hand_on());
        let mut tenth = second.clone();
        for _ in 0..8 {
            tenth = next(&tenth);
        }
        tenth.handed_on_at = second.handed_on_at;
        assert_eq!(tenth, second);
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

    /// The words beside a refusal speak of each mark it has once, by the
    /// reason where there is one, and of no other.
    #[test]
    fn what_is_said_of_a_refusal_speaks_of_its_own_marks_alone() {
        let lacked = |standing, because| LackedResource {
            name: "folder:/srv/notes".into(),
            standing,
            because,
        };
        let said = |lacks: Vec<LackedResource>, name_in: Option<&str>| {
            let refusal = ResourceRefusal {
                lacks,
                open: Vec::new(),
                name_in: name_in.map(str::to_owned),
            };
            about_refused(&refusal, true)
        };
        let marks = |text: &str| -> Vec<String> {
            let all = [
                "can_take",
                "must_ask",
                "cannot_have",
                "declined",
                "unanswered",
                "nobody_to_ask",
                "not_found",
                "not_offered",
            ];
            all.iter()
                .filter(|mark| text.contains(&format!("`{mark}`")))
                .map(|mark| (*mark).to_owned())
                .collect()
        };

        let twice = said(
            vec![lacked(CanTake, None), lacked(CanTake, None)],
            Some(NEEDS),
        );
        assert_eq!(marks(&twice), ["can_take"]);
        assert_eq!(twice.matches("`can_take`").count(), 1, "{twice}");
        let both = said(
            vec![
                lacked(MustAsk, Some(RefusedBecause::Declined)),
                lacked(CannotHave, None),
            ],
            Some(NEEDS),
        );
        assert_eq!(marks(&both), ["cannot_have", "declined"]);
        // A tool that takes no names is not told to name anything itself.
        assert!(said(vec![lacked(MustAsk, None)], None).contains("a tool that has that parameter"));
        assert!(said(Vec::new(), Some(NEEDS)).contains("does not say which"));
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
