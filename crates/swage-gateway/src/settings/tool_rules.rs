//! A bundle's name is written in files and definitions the Tools page does
//! not own. Check what every rule would cover before publishing anything,
//! both as it will run now and as it will read after a restart.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::Value;
use swage_config::ToolPermissionConfig as Rules;
use swage_core::ScopeLocation;
use swage_protocol::client::runtime_settings::PartialToolPermissionConfig;
use swage_tool::permission::{allows_name, denies_name};

use super::{choices, scope_files};
use crate::error::ApiError;
use crate::state::AppState;

mod renames;

pub(super) use self::renames::{Renames, RuleChanges};
use self::renames::{RuleDefinition, RuleFile, Stored};

type Bundles = BTreeMap<String, Vec<String>>;
/// The bundles a save says it renames, old name to new.
type Said = BTreeMap<String, String>;

/// The draft gives us the resulting table. A name present on both
/// sides may have been reused, even in a swap where no key disappears.
/// Independent membership edits can still merge in place. A caller that
/// says which bundles it renames leaves nothing to infer from the rest.
fn affected_bundles(read: &Bundles, edited: &Bundles, said: Option<&Said>) -> BTreeSet<String> {
    if let Some(said) = said {
        let gone = read.keys().filter(|name| !edited.contains_key(*name));
        let new = edited.keys().filter(|name| !read.contains_key(*name));
        let moved = said.iter().flat_map(|(from, to)| [from, to]);
        return gone.chain(new).chain(moved).cloned().collect();
    }
    let mut names = BTreeSet::new();
    // A whole bundle can move without the destination gaining a tool.
    // Keep the previous members of every changed name, since another
    // bundle may take the source name in the same save.
    let mut previous_bundles: BTreeMap<BTreeSet<&String>, Vec<&String>> = BTreeMap::new();
    let mut losses: BTreeMap<&str, Vec<&String>> = BTreeMap::new();
    for (name, members) in read {
        let next = edited.get(name);
        if next == Some(members) {
            continue;
        }
        if next.is_none() {
            names.insert(name.clone());
        }
        previous_bundles
            .entry(BTreeSet::from_iter(members))
            .or_default()
            .push(name);
        for tool in members {
            if next.is_none_or(|tools| !tools.contains(tool)) {
                losses.entry(tool).or_default().push(name);
            }
        }
    }
    for (name, members) in edited {
        let prior = read.get(name);
        if prior == Some(members) {
            continue;
        }
        if prior.is_none() {
            names.insert(name.clone());
        }
        let whole = previous_bundles.get(&BTreeSet::from_iter(members));
        let gains = members
            .iter()
            .filter(|tool| prior.is_none_or(|tools| !tools.contains(tool)))
            .filter_map(|tool| losses.get(tool.as_str()));
        // Check both ends of a move. A reordered list can match itself.
        for source in whole.into_iter().chain(gains).flatten() {
            if *source != name {
                names.insert(name.clone());
                names.insert((*source).clone());
            }
        }
    }
    names
}

/// Check before either merge loses the evidence of a concurrent change.
pub(super) fn check_bundle_edits(
    read: &Bundles,
    edited: &Bundles,
    held: &Bundles,
    said: Option<&Said>,
) -> Result<(), ApiError> {
    // A membership edit needs a bundle to apply to. Replaying the
    // whole list against a missing name would undo a deletion or rename.
    for (name, members) in read {
        if edited.get(name).is_some_and(|draft| draft != members) && !held.contains_key(name) {
            return Err(ApiError::conflict(format!(
                "Bundle '{name}' was removed or renamed. Nothing was saved. Check which bundle should hold these tools."
            )));
        }
    }
    for name in affected_bundles(read, edited, said) {
        if read.get(&name) != held.get(&name) {
            return Err(ApiError::conflict(format!(
                "Bundle '{name}' changed elsewhere. Nothing was saved. Reload Settings and check its tools before renaming or removing it."
            )));
        }
    }
    Ok(())
}

/// Check a save and find what else it has to change. The guard holds the
/// plugin catalogue the save was checked against until the write.
pub(super) async fn check_tool_rules(
    state: &AppState,
    before: &Rules,
    next: &Rules,
    file: &Rules,
    written: &Rules,
    said: Option<&Said>,
) -> Result<(Option<tokio::sync::OwnedMutexGuard<()>>, RuleChanges), ApiError> {
    // A pattern kept by an older installation must not block unrelated saves.
    for entry in &next.deny {
        if !before.deny.contains(entry)
            && entry.contains(['*', '?', '['])
            && let Err(error) = glob::Pattern::new(entry)
        {
            return Err(ApiError::validation(format!(
                "Tool deny rule '{entry}' is not a valid pattern ({error}). Use * for any text or ? for one character."
            )));
        }
    }
    check_bundle_edits(&before.bundles, &next.bundles, &file.bundles, said)?;
    let names = affected_bundles(&before.bundles, &next.bundles, said);
    if names.is_empty() {
        return Ok((None, RuleChanges::default()));
    }
    let catalogue = state.plugins.hold_installs().await;
    let tools = choices::rule_tool_names(state).await?;
    let renames = Renames::between(state, &before.bundles, &next.bundles, said).await?;
    let scopes = scopes(state, &renames).await?;
    let definitions = definitions(state, &renames, &scopes).await?;
    let install = super::global_config_path(&state.config_root);
    let awaiting_restart = before != file;
    let mut withheld = BTreeSet::new();
    let mut readings = vec![(before, next)];
    if awaiting_restart || next != written {
        readings.push((file, written));
    }
    for (before, after) in readings {
        // The rules follow a renamed bundle. What its tools become in the
        // same save is an edit of its own, as it is without the rename. An
        // empty bundle keeps its new tools here: with none, a rule already
        // waiting under the new name would seem to gain nothing.
        let mut moved_only = after.clone();
        for (from, to) in renames.iter() {
            if let (Some(members), Some(moved)) =
                (before.bundles.get(from), moved_only.bundles.get_mut(to))
                && !members.is_empty()
            {
                moved.clone_from(members);
            }
        }
        let save = Save {
            install: &install,
            stored: file,
            awaiting_restart,
            before,
            after,
            said,
            names: &names,
            renames: &renames,
            tools: &tools,
        };
        // Every rule in the way is named at once, so that following the
        // words is enough whichever files hold them.
        let mut refusals: Vec<String> = Vec::new();
        let mut check =
            |scope: &Scope, definition: Option<&RuleDefinition>, now: &Rules, next: &Rules| {
                let found = save.check(scope, definition, now, next);
                for refusal in found.refusals {
                    if !refusals.contains(&refusal) {
                        refusals.push(refusal);
                    }
                }
                if found.withholds {
                    withheld.insert(deny_place(&state.config_root, scope, definition));
                }
            };
        for scope in &scopes {
            let now = scope.resolve(before, |file| &file.now);
            let next = scope.resolve(&moved_only, |file| &file.next);
            check(scope, None, &now, &next);
            for (definition, topic) in &definitions {
                if scope.runs(&definition.stored, topic.as_ref(), &scopes)
                    && let Some(now) = denials(definition.stored.permissions(), &now)
                    && let Some(next) = denials(&definition.next, &next)
                {
                    check(scope, Some(definition), &now, &next);
                }
            }
        }
        if !refusals.is_empty() {
            refusals.push("Nothing was saved.".to_owned());
            return Err(ApiError::validation(refusals.join(" ")));
        }
    }
    let changes = RuleChanges::new(
        &renames,
        scopes.into_iter().flat_map(|scope| scope.files),
        definitions.into_iter().map(|(definition, _)| definition),
        withheld.into_iter().collect(),
    );
    Ok((Some(catalogue), changes))
}

/// Where rules are read: the installation alone, or a topic or an agent with
/// the files read over it, the outermost first.
#[derive(Default)]
struct Scope {
    topic: Option<ScopeLocation>,
    agent: Option<String>,
    files: Vec<RuleFile>,
}

impl Scope {
    fn resolve(
        &self,
        install: &Rules,
        reading: fn(&RuleFile) -> &PartialToolPermissionConfig,
    ) -> Rules {
        self.files
            .iter()
            .fold(
                PartialToolPermissionConfig::from(install.clone()),
                |merged, file| merged.overlay(reading(file).clone()),
            )
            .resolve()
    }

    /// Whether a definition can run here. One kept to a topic reads that
    /// topic's files, where it has any, and never the installation alone.
    fn runs(&self, definition: &Stored, topic: Option<&ScopeLocation>, scopes: &[Self]) -> bool {
        if let (Stored::Agent(agent), Some(id)) = (definition, &self.agent)
            && agent.id != *id
        {
            return false;
        }
        match (topic, &self.topic) {
            (None, _) => true,
            (Some(_), here @ Some(_)) => here.as_ref() == topic,
            (Some(_), None) => topic_files(topic, scopes).is_none(),
        }
    }
}

fn topic_files<'a>(topic: Option<&ScopeLocation>, scopes: &'a [Scope]) -> Option<&'a Scope> {
    scopes
        .iter()
        .find(|scope| topic.is_some() && scope.topic.as_ref() == topic && scope.agent.is_none())
}

fn defined_in<'a>(files: &'a [RuleFile], name: &str) -> Option<(&'a Path, &'a Vec<String>)> {
    files.iter().rev().find_map(|file| {
        let members = file.now.bundles.as_ref()?.get(name)?;
        Some((file.path.as_path(), members))
    })
}

async fn scopes(state: &AppState, renames: &Renames) -> Result<Vec<Scope>, ApiError> {
    let root = &state.config_root;
    let mut scopes = vec![Scope::default()];
    for layer in scope_files::scope_layers(root) {
        // Overlay only the permissions. A topic's model catalogue may
        // rely on an agent layer which has no part in the topic's rules.
        let mut files: Vec<RuleFile> = Vec::new();
        for (level, directory) in
            swage_config::configuration_hierarchy(root, &layer.scope, layer.agent.as_deref())
                .into_iter()
                .skip(1)
        {
            let path: PathBuf = directory.join("config.toml");
            let read = crate::scope_config::read_partial(&path, &level).await?;
            if let Some(tools) = read.runtime.tools {
                let rules = tools.permissions;
                let own = rules.bundles.clone().unwrap_or_default();
                let file = RuleFile::new(renames, path, level, rules, |name| {
                    own.contains_key(name) || defined_in(&files, name).is_some()
                });
                files.push(file);
            }
        }
        scopes.push(Scope {
            topic: Some(layer.scope),
            agent: layer.agent,
            files,
        });
    }
    Ok(scopes)
}

/// Every stored definition with tool rules, and the topic it is kept to.
async fn definitions(
    state: &AppState,
    renames: &Renames,
    scopes: &[Scope],
) -> Result<Vec<(RuleDefinition, Option<ScopeLocation>)>, ApiError> {
    use swage_core::GatewayError;
    let storage = state.storage.as_ref();
    let mut stored = Vec::new();
    let agents = storage.list_agent_definitions(None).await;
    for agent in agents.map_err(GatewayError::from)? {
        stored.push((Stored::Agent(agent), None));
    }
    let topics = state.topic_store.list_scopes().await;
    for topic in topics.map_err(GatewayError::from)? {
        let agents = storage.list_agent_definitions(Some(topic.id)).await;
        for agent in agents.map_err(GatewayError::from)? {
            stored.push((Stored::Agent(agent), Some(topic.location())));
        }
    }
    let tasks = storage.list_task_definitions().await;
    for task in tasks.map_err(GatewayError::from)? {
        stored.push((Stored::Task(task), None));
    }
    Ok(stored
        .into_iter()
        .filter(|(definition, _)| definition.permissions().is_object())
        .map(|(definition, topic)| {
            // In its own topic a name can stand for that topic's bundle.
            let files = topic_files(topic.as_ref(), scopes);
            let own =
                |name: &str| files.is_some_and(|scope| defined_in(&scope.files, name).is_some());
            (RuleDefinition::new(renames, definition, own), topic)
        })
        .collect())
}

/// What a definition denies where `scope` holds. Nothing it allows depends
/// on a bundle a save here can change. One whose rules do not parse is
/// refused or ignored where it runs.
fn denials(permissions: &Value, scope: &Rules) -> Option<Rules> {
    let mut rules = crate::turn::definition_permissions(permissions, &scope.bundles).ok()?;
    rules.allow.clear();
    rules.require_approval.clear();
    Some(rules)
}

/// One reading of the installation's rules before and after a save: those in
/// force, or those in its file, which wait for a restart where they differ.
struct Save<'a> {
    install: &'a Path,
    stored: &'a Rules,
    awaiting_restart: bool,
    before: &'a Rules,
    after: &'a Rules,
    said: Option<&'a Said>,
    names: &'a BTreeSet<String>,
    renames: &'a Renames,
    tools: &'a BTreeSet<String>,
}

/// What a save would do to the rules of one place.
#[derive(Default)]
struct Found {
    refusals: Vec<String>,
    /// A deny rule already held a bundle's new name, which stood for nothing.
    withholds: bool,
}

/// Where the person finds the deny rule that holds in a place.
fn deny_place(root: &Path, scope: &Scope, definition: Option<&RuleDefinition>) -> String {
    let file = || {
        let sets = |file: &&RuleFile| file.now.deny.is_some();
        scope.files.iter().rev().find(sets)
    };
    match definition {
        Some(definition) => definition.stored.name(),
        None => file().map_or_else(|| "Settings → Tools".to_owned(), |file| file.place(root)),
    }
}

/// A rule that would come to cover other tools.
struct Changed<'a> {
    field: &'static str,
    page: &'static str,
    /// Whether a file sets this list in place of the installation's.
    sets: fn(&PartialToolPermissionConfig) -> bool,
    list: fn(&Rules) -> Vec<&str>,
    now: &'a Rules,
}

impl Save<'_> {
    fn check(
        &self,
        scope: &Scope,
        definition: Option<&RuleDefinition>,
        now: &Rules,
        next: &Rules,
    ) -> Found {
        let mut found = Found::default();
        let local = |name: &str| {
            defined_in(&scope.files, name).is_some()
                || definition.is_some_and(|d| d.stored.permissions()["bundles"].get(name).is_some())
        };
        // Two groups using the same name cannot both be followed by
        // staging both names. Equal members today do not make them the
        // same group when someone edits one of them tomorrow.
        let ambiguous = |name: &str| {
            !local(name)
                && self.said.is_some_and(|said| {
                    said.iter().any(|(from, to)| {
                        from != to && !self.renames.contains(from) && (name == from || name == to)
                    })
                })
        };
        // Approval rules are saved separately. Neither losing their bundle
        // nor acquiring a new one can be part of an edit here.
        let approvals = Changed {
            field: "require_approval",
            page: "Settings → Security",
            sets: |rules| rules.require_approval.is_some(),
            list: |rules| {
                let entries = rules.require_approval.iter();
                entries.map(|entry| entry.tool_name()).collect()
            },
            now,
        };
        let mut asked = (approvals.list)(now);
        asked.retain(|name| {
            ambiguous(name)
                || (self.names.contains(*name) && now.bundles.get(*name) != next.bundles.get(*name))
        });
        asked.sort_unstable();
        if !asked.is_empty() {
            let refusal = self.refuse(scope, definition, &approvals, &asked);
            found.refusals.push(refusal);
        }
        // Only the affected rules are moving. Keep literal members even
        // when their tools are unavailable, and count a label as a tool in
        // its own right when the installation knows that tool.
        // When only adding bundles, a new grant for a new name is an
        // explicit choice. Existing rules still need protection if a draft
        // restored the old name and kept the destination as well.
        let additions_only = self
            .names
            .iter()
            .all(|name| !now.bundles.contains_key(name));
        let affected = |rules: &Rules| {
            let mut rules = rules.clone();
            let moving = |name: &String, held: &[String]| {
                self.names.contains(name) && (!additions_only || held.contains(name))
            };
            rules.allow.retain(|name| moving(name, &now.allow));
            rules.deny.retain(|name| moving(name, &now.deny));
            crate::turn::expanded_permissions(&rules, &rules, self.tools)
        };
        let (prior, after) = (affected(now), affected(next));
        // A denial of a name that stands for nothing was written for a
        // bundle to come. It may take hold, since it only withholds more.
        let awaited = |tool: &str| {
            self.names.iter().any(|name| {
                let holds = |members: &Vec<String>| members.iter().any(|member| member == tool);
                now.deny.contains(name)
                    && !now.bundles.contains_key(name)
                    && !self.tools.contains(name)
                    && next.bundles.get(name).is_some_and(holds)
            })
        };
        // The membership edit belongs to the installation's group. If
        // only one end of a rename resolves locally, check the actual
        // members on the other end too, before accepting an inherited rule.
        let displaced = |held: &[String], moved: &[String]| {
            held.iter().any(|entry| ambiguous(entry))
                || self.renames.iter().any(|(from, to)| {
                    held.iter().any(|entry| entry == from)
                        && moved.iter().any(|entry| entry == to)
                        && local(from) != local(to)
                        && (if local(from) {
                            now.bundles.get(from) != self.after.bundles.get(to)
                        } else {
                            next.bundles.get(to) != self.after.bundles.get(to)
                        })
                })
        };
        let mut allow = displaced(&now.allow, &next.allow);
        let mut deny = displaced(&now.deny, &next.deny);
        for name in self.names {
            let members = now
                .bundles
                .get(name)
                .into_iter()
                .chain(next.bundles.get(name))
                .flatten();
            for tool in members.chain(self.tools.get(name)) {
                let allows = |list: &[String]| allows_name(list, tool, |_, _| false);
                let denies = |list: &[String]| denies_name(list, tool, |_, _| false);
                allow |= allows(&prior.allow) != allows(&after.allow);
                match (denies(&prior.deny), denies(&after.deny)) {
                    (false, true) if awaited(tool) => found.withholds = true,
                    (before, after) => deny |= before != after,
                }
            }
        }
        let allow = allow.then_some(Changed {
            field: "allow",
            page: "Settings → Tools",
            sets: |rules| rules.allow.is_some(),
            list: |rules| rules.allow.iter().map(String::as_str).collect(),
            now,
        });
        let deny = deny.then_some(Changed {
            field: "deny",
            page: "Settings → Tools",
            sets: |rules| rules.deny.is_some(),
            list: |rules| rules.deny.iter().map(String::as_str).collect(),
            now,
        });
        for rule in allow.into_iter().chain(deny) {
            let (first, second) = ((rule.list)(now), (rule.list)(next));
            let labels = self
                .names
                .iter()
                .map(String::as_str)
                .filter(|name| first.contains(name) || second.contains(name))
                .collect::<Vec<_>>();
            let refusal = self.refuse(scope, definition, &rule, &labels);
            found.refusals.push(refusal);
        }
        found
    }

    /// Name the rule and where it is written, then what to do. Following the
    /// words has to work the first time, so each case has its own.
    fn refuse(
        &self,
        scope: &Scope,
        definition: Option<&RuleDefinition>,
        rule: &Changed<'_>,
        labels: &[&str],
    ) -> String {
        let field = rule.field;
        let source = scope.files.iter().rev().find(|file| (rule.sets)(&file.now));
        let place = match (definition, source) {
            (Some(definition), _) => {
                format!("The {field} rule of {}", definition.stored.name())
            }
            (None, Some(file)) => format!("The tools.{field} rule in {}", file.path.display()),
            // An edit waiting for restart may already have removed the
            // running rule from the installation file.
            (None, None) => {
                let stored = (rule.list)(self.stored);
                let written = (rule.list)(rule.now)
                    .iter()
                    .any(|name| self.names.contains(*name) && stored.contains(name));
                if written {
                    format!("The tools.{field} rule in {}", self.install.display())
                } else {
                    format!("The tools.{field} rule in {}", rule.page)
                }
            }
        };
        format!(
            "{place} would cover different tools ({}). {}",
            labels.join(", "),
            self.advice(scope, definition, rule, labels)
        )
    }

    fn advice(
        &self,
        scope: &Scope,
        definition: Option<&RuleDefinition>,
        rule: &Changed<'_>,
        labels: &[&str],
    ) -> String {
        // A bundle a definition or a file sets out for itself is what the
        // name means there.
        let defined = |name: &str| {
            let own = definition.is_some_and(|definition| {
                definition.stored.permissions()["bundles"]
                    .get(name)
                    .is_some()
            });
            if own {
                definition
                    .map(|definition| format!("the definition of {}", definition.stored.name()))
            } else {
                defined_in(&scope.files, name).map(|(path, _)| path.display().to_string())
            }
        };
        for (from, to) in self.renames.iter() {
            if labels.contains(&to)
                && defined(to).is_none()
                && !self.tools.contains(to)
                && let Some((path, members)) = defined_in(&scope.files, from)
            {
                let line = toml::to_string(&BTreeMap::from([(to, members)])).unwrap_or_default();
                return format!(
                    "Bundle '{from}' is defined in {}, for that file's own use. Add this line beside it, then rename the bundle again: {}",
                    path.display(),
                    line.trim()
                );
            }
        }
        let named = (rule.list)(rule.now);
        for name in labels {
            if self.before.bundles.contains_key(*name) || !self.after.bundles.contains_key(*name) {
                continue;
            }
            let taken = if let Some(place) = defined(name) {
                format!("Bundle '{name}' is defined in {place}.")
            } else if self.tools.contains(*name) {
                format!("'{name}' is also the name of a tool.")
            } else if !named.contains(name) || rule.field == "require_approval" {
                continue;
            } else {
                return self.waiting_rule(name, |from| defined(from).is_none());
            };
            return format!("{taken} Choose another name for the bundle.");
        }
        if rule.field == "require_approval" {
            return self.approval_advice(rule.now, labels);
        }
        for name in labels {
            if !self.before.bundles.contains_key(*name) || self.after.bundles.contains_key(*name) {
                continue;
            }
            let tools = match rule.now.bundles.get(*name) {
                Some(members) if !members.is_empty() => members.join(", "),
                _ => return format!("Take '{name}' out of that rule first."),
            };
            if !self.renames.contains(name) {
                if let Some(said) = self.said {
                    // Its new name was another bundle's until this save.
                    if said.contains_key(*name) {
                        continue;
                    }
                    return format!(
                        "To remove '{name}', first name its tools in that rule in its place ({tools}), or take '{name}' out of the rule."
                    );
                }
                if let Some(twins) = self.renamed_together(name) {
                    return format!(
                        "{twins} hold the same tools, so this change does not show which of them took which new name. Rename one of them, let it save, then rename the next."
                    );
                }
                return format!(
                    "To rename '{name}', save its new name before changing its tools. To remove it, first name its tools in that rule in its place ({tools}), or take '{name}' out of the rule."
                );
            }
        }
        if self.awaiting_restart {
            return "Changes made in config.toml are waiting for a restart. Restart Swage, then try again."
                .to_owned();
        }
        "Make changes to these bundles one at a time: undo one, let the other save, then make it again."
            .to_owned()
    }

    /// The bundles that lost their names together with `name` and hold its
    /// tools, where a new bundle holds them too.
    fn renamed_together(&self, name: &str) -> Option<String> {
        let held = |members: &Vec<String>| members.iter().cloned().collect::<BTreeSet<_>>();
        let tools = held(self.before.bundles.get(name)?);
        let only_in = |these: &Bundles, those: &Bundles| -> Vec<String> {
            these
                .iter()
                .filter(|(name, members)| !those.contains_key(*name) && held(members) == tools)
                .map(|(name, _)| format!("'{name}'"))
                .collect()
        };
        let gone = only_in(&self.before.bundles, &self.after.bundles);
        let new = only_in(&self.after.bundles, &self.before.bundles);
        (gone.len() > 1 && !new.is_empty()).then(|| gone.join(" and "))
    }

    /// An allow rule already holds a name that is no bundle yet, so it gives
    /// nothing. Written for the bundle as it is now called, it would follow.
    fn waiting_rule(&self, name: &str, installed: impl Fn(&str) -> bool) -> String {
        let from = self
            .renames
            .iter()
            .find(|(from, to)| *to == name && !self.tools.contains(*from) && installed(from));
        let write = match from {
            Some((from, _)) => {
                format!("write '{from}' in its place, and the rename will change it to '{name}'")
            }
            None => format!(
                "name the tools in its place ({})",
                self.after
                    .bundles
                    .get(name)
                    .map(|members| members.join(", "))
                    .unwrap_or_default()
            ),
        };
        format!(
            "It already names '{name}', which is no bundle yet, so it allows none of these tools. If it is meant for this bundle, {write}. If not, take '{name}' out of it. Then make this change again."
        )
    }

    /// An approval rule does not follow a bundle, so it has to name the tools.
    fn approval_advice(&self, now: &Rules, labels: &[&str]) -> String {
        let quoted: Vec<_> = labels.iter().map(|name| format!("'{name}'")).collect();
        let names = quoted.join(" and ");
        let members = |name: &&str| now.bundles.get(*name).or(self.after.bundles.get(*name));
        let mut tools: Vec<&str> = Vec::new();
        for tool in labels.iter().filter_map(members).flatten() {
            if !tools.contains(&tool.as_str()) {
                tools.push(tool);
            }
        }
        if tools.is_empty() {
            return format!("Take {names} out of that rule, then make this change again.");
        }
        let tools = tools.join(", ");
        if labels.iter().any(|name| now.bundles.contains_key(*name)) {
            return format!(
                "To go on being asked about these tools, name each of them in that rule in place of {names}: {tools}. Then make this change again."
            );
        }
        format!(
            "It already names {names}, which is no bundle yet, so it asks about none of these tools. To be asked about them, name each of them in place of {names}: {tools}. If not, take {names} out of it. Then make this change again."
        )
    }
}
