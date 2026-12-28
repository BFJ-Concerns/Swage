//! Taking the rules that name a bundle along when it gets a new name.
//!
//! The rules in a topic's or an agent's file and in a stored definition
//! cannot change in one write with the settings. They name both bundles
//! until the settings are saved, so a save that stops at any point leaves
//! every tool allowed or withheld as it was.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use swage_config::HierarchyLevel;
use swage_protocol::client::runtime_settings::PartialToolPermissionConfig;
use swage_storage::{AgentDefinition, TaskDefinition};

use super::Bundles;
use crate::config_change::{ConfigChange, ConfigChangeCaller, record_config_change};
use crate::error::ApiError;
use crate::settings::choices;
use crate::state::AppState;

/// The bundles a save gives a new name. A caller can say which they are.
/// Where one sends the resulting lists alone, a rename is one name gone and
/// one new name with exactly its tools. That can take a removal and an
/// addition for a rename, and the rules cover the same tools either way.
pub(in crate::settings) struct Renames {
    names: BTreeMap<String, String>,
    tools: BTreeSet<String>,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Step {
    BothNames,
    NewName,
}

impl Renames {
    pub(in crate::settings) async fn between(
        state: &AppState,
        before: &Bundles,
        after: &Bundles,
        said: Option<&BTreeMap<String, String>>,
    ) -> Result<Self, ApiError> {
        let held = |members: &[String]| members.iter().cloned().collect::<BTreeSet<_>>();
        let gone = || before.iter().filter(|(name, _)| !after.contains_key(*name));
        let new = || after.iter().filter(|(name, _)| !before.contains_key(*name));
        let names: BTreeMap<_, _> = if let Some(said) = said {
            let mut taken = BTreeSet::new();
            for (from, to) in said {
                if !before.contains_key(from) || !after.contains_key(to) || !taken.insert(to) {
                    return Err(ApiError::validation(format!(
                        "This save says bundle '{from}' was renamed to '{to}', but its bundles do not show that. Nothing was saved."
                    )));
                }
            }
            // A name in use on both sides stands for two bundles, and a rule
            // that holds it does not say which it was written for.
            said.iter()
                .filter(|(from, to)| !after.contains_key(*from) && !before.contains_key(*to))
                .map(|(from, to)| (from.clone(), to.clone()))
                .collect()
        } else {
            gone()
                .filter_map(|(from, members)| {
                    let alike = |entry: &(&String, &Vec<String>)| held(entry.1) == held(members);
                    let (to, _) = new().find(alike)?;
                    (new().filter(alike).count() == 1 && gone().filter(alike).count() == 1)
                        .then(|| (from.clone(), to.clone()))
                })
                .collect()
        };
        let tools = if names.is_empty() {
            BTreeSet::new()
        } else {
            choices::rule_tool_names(state).await?
        };
        Ok(Self { names, tools })
    }

    /// Put the new names in a list of the installation's own, which is saved
    /// with the bundles.
    pub(in crate::settings) fn follow(&self, list: &mut Vec<String>) {
        self.move_rules(list, Step::NewName, |_| false);
    }

    pub(super) fn contains(&self, from: &str) -> bool {
        self.names.contains_key(from)
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.names
            .iter()
            .map(|(from, to)| (from.as_str(), to.as_str()))
    }

    /// `own` says which names stand for a bundle defined beside the rule,
    /// which a save of the settings leaves alone.
    fn move_rules(&self, list: &mut Vec<String>, step: Step, own: impl Fn(&str) -> bool) {
        let mut moved: Vec<String> = Vec::with_capacity(list.len());
        for entry in list.iter() {
            let to = self.names.get(entry).filter(|_| !own(entry));
            // The rule can also mean a tool of that name, or be a pattern.
            let stays = step == Step::BothNames
                || self.tools.contains(entry)
                || entry.contains(['*', '?', '[']);
            if to.is_none() || stays {
                moved.push(entry.clone());
            }
            if let Some(to) = to
                && !list.contains(to)
                && !moved.contains(to)
            {
                moved.push(to.clone());
            }
        }
        *list = moved;
    }

    pub(super) fn in_file(
        &self,
        rules: &PartialToolPermissionConfig,
        step: Step,
        own: impl Fn(&str) -> bool,
    ) -> PartialToolPermissionConfig {
        let mut rules = rules.clone();
        for list in [&mut rules.allow, &mut rules.deny].into_iter().flatten() {
            self.move_rules(list, step, &own);
        }
        rules
    }

    /// A definition's `allow` reads no bundle but its own, so only its
    /// `deny` can name one of the installation's.
    fn in_definition(&self, permissions: &Value, step: Step, own: impl Fn(&str) -> bool) -> Value {
        let mut next = permissions.clone();
        let Some(entries) = next["deny"].as_array_mut() else {
            return permissions.clone();
        };
        let mut deny: Vec<String> = entries
            .iter()
            .filter_map(|entry| entry.as_str().map(str::to_owned))
            .collect();
        self.move_rules(&mut deny, step, |name| {
            own(name) || permissions["bundles"].get(name).is_some()
        });
        *entries = deny.into_iter().map(Value::String).collect();
        next
    }
}

/// A topic's or an agent's file: its tool rules as they stand and as they
/// are to read.
pub(super) struct RuleFile {
    pub(super) path: PathBuf,
    level: HierarchyLevel,
    pub(super) now: PartialToolPermissionConfig,
    both: PartialToolPermissionConfig,
    prepared: Option<String>,
    pub(super) next: PartialToolPermissionConfig,
}

impl RuleFile {
    pub(super) fn new(
        renames: &Renames,
        path: PathBuf,
        level: HierarchyLevel,
        now: PartialToolPermissionConfig,
        own: impl Fn(&str) -> bool,
    ) -> Self {
        Self {
            prepared: None,
            both: renames.in_file(&now, Step::BothNames, &own),
            next: renames.in_file(&now, Step::NewName, &own),
            path,
            level,
            now,
        }
    }

    pub(super) fn place(&self, root: &Path) -> String {
        let path = self.path.strip_prefix(root).unwrap_or(&self.path);
        path.display().to_string()
    }
}

/// A stored definition, whose deny rules can name the installation's
/// bundles, and its rules as they are to read.
pub(super) struct RuleDefinition {
    pub(super) stored: Stored,
    both: Value,
    pub(super) next: Value,
}

pub(super) enum Stored {
    Agent(AgentDefinition),
    Task(TaskDefinition),
}

impl RuleDefinition {
    pub(super) fn new(renames: &Renames, stored: Stored, own: impl Fn(&str) -> bool) -> Self {
        let now = stored.permissions();
        Self {
            both: renames.in_definition(now, Step::BothNames, &own),
            next: renames.in_definition(now, Step::NewName, &own),
            stored,
        }
    }

    async fn write(&self, state: &AppState, permissions: &Value) -> Result<Value, ApiError> {
        let permissions = permissions.clone();
        match &self.stored {
            Stored::Agent(agent) => serde_json::to_value(
                crate::service::replace_agent_tool_permissions(state, agent, permissions).await?,
            ),
            Stored::Task(task) => serde_json::to_value(
                crate::service::replace_task_tool_permissions(state, task, permissions).await?,
            ),
        }
        .map_err(|error| ApiError::internal(error.to_string()))
    }
}

impl Stored {
    pub(super) fn permissions(&self) -> &Value {
        match self {
            Self::Agent(agent) => &agent.tool_permissions,
            Self::Task(task) => &task.tool_permissions,
        }
        .as_ref()
        .unwrap_or(&Value::Null)
    }

    /// The definition as a person knows it.
    pub(super) fn name(&self) -> String {
        match self {
            Self::Agent(agent) => format!("agent {}", agent.display_name),
            Self::Task(task) => format!("task {}", task.id),
        }
    }
}

/// What a checked save has to change beside the settings.
#[derive(Default)]
pub(in crate::settings) struct RuleChanges {
    renamed: String,
    files: Vec<RuleFile>,
    definitions: Vec<RuleDefinition>,
    /// Where a deny rule already held a bundle's new name and takes hold.
    pub(in crate::settings) withheld: Vec<String>,
}

impl RuleChanges {
    pub(super) fn new(
        renames: &Renames,
        files: impl Iterator<Item = RuleFile>,
        definitions: impl Iterator<Item = RuleDefinition>,
        withheld: Vec<String>,
    ) -> Self {
        let mut seen = BTreeSet::new();
        Self {
            withheld,
            renamed: renames
                .iter()
                .map(|(from, to)| format!("'{from}' to '{to}'"))
                .collect::<Vec<_>>()
                .join(", "),
            files: files
                .filter(|file| file.now != file.next && seen.insert(file.path.clone()))
                .collect(),
            definitions: definitions
                .filter(|definition| *definition.stored.permissions() != definition.next)
                .collect(),
        }
    }

    /// Keep the last read before any write with the caller. Files already
    /// naming both bundles need no write until the rename is settled.
    pub(in crate::settings) async fn prepare_first_write(&mut self) -> Result<(), ApiError> {
        if let Some(file) = self.files.iter_mut().find(|file| file.now != file.both) {
            file.prepared = Some(edited_lists(file, &file.now, &file.both).await?);
        }
        Ok(())
    }

    /// Before the settings are written: name both bundles in every rule. A
    /// failure puts back what had already changed.
    pub(in crate::settings) async fn name_both(&self, state: &AppState) -> Result<(), ApiError> {
        for (at, file) in self.files.iter().enumerate() {
            let result = match &file.prepared {
                Some(text) => crate::settings::write_config_atomically(&file.path, text).await,
                None => write_lists(file, &file.now, &file.both).await,
            };
            if let Err(error) = result {
                put_back(state, &self.files[..at], &[]).await;
                return Err(error);
            }
        }
        for (at, definition) in self.definitions.iter().enumerate() {
            if let Err(error) = definition.write(state, &definition.both).await {
                put_back(state, &self.files, &self.definitions[..at]).await;
                return Err(error);
            }
        }
        Ok(())
    }

    /// The settings were not saved after all.
    pub(in crate::settings) async fn undo(&self, state: &AppState) {
        put_back(state, &self.files, &self.definitions).await;
    }

    /// Once the settings are in force: take the old names out, record each
    /// change, and say for the person where the rules were.
    pub(in crate::settings) async fn settle(
        &self,
        state: &AppState,
        caller: ConfigChangeCaller<'_>,
    ) -> Result<Vec<String>, ApiError> {
        let mut settled = Vec::new();
        let mut unfinished = Vec::new();
        let mut note = |place: String, result: Result<(), ApiError>| match result {
            Ok(()) => settled.push(place),
            Err(error) => unfinished.push(format!("{place} ({})", error.message())),
        };
        for file in &self.files {
            let place = file.place(&state.config_root);
            let lists = |rules: &PartialToolPermissionConfig| json!({"allow": rules.allow, "deny": rules.deny});
            let result = async {
                write_lists(file, &file.both, &file.next).await?;
                let change = ("tool_rules", place.as_str(), "rename_tool_bundle");
                let states = (lists(&file.now), lists(&file.next));
                self.record(state, caller, change, &place, states).await
            }
            .await;
            note(place, result);
        }
        for definition in &self.definitions {
            let place = definition.stored.name();
            let result = async {
                let new = definition.write(state, &definition.next).await?;
                let (kind, id, action, prior) = match &definition.stored {
                    Stored::Agent(agent) => (
                        "agent_definition",
                        crate::service::scoped_entity_id(&agent.id, agent.topic_id),
                        "upsert_agent_definition",
                        serde_json::to_value(agent),
                    ),
                    Stored::Task(task) => (
                        "task_definition",
                        task.id.clone(),
                        "upsert_task_definition",
                        serde_json::to_value(task),
                    ),
                };
                let prior = prior.map_err(|error| ApiError::internal(error.to_string()))?;
                self.record(state, caller, (kind, &id, action), &place, (prior, new))
                    .await
            }
            .await;
            note(place, result);
        }
        if !self.definitions.is_empty() {
            let _ = state
                .broadcast
                .send(swage_protocol::client::websocket::ServerEvent::AgentDefinitionsChanged);
        }
        if unfinished.is_empty() {
            return Ok(settled);
        }
        Err(ApiError::internal(format!(
            "Settings saved, and every rule covers the tools it did, but renaming the bundle {} \
             was not finished or not recorded in {}",
            self.renamed,
            unfinished.join("; ")
        )))
    }

    async fn record(
        &self,
        state: &AppState,
        caller: ConfigChangeCaller<'_>,
        (entity_kind, entity_id, action): (&str, &str, &str),
        place: &str,
        (prior, new): (Value, Value),
    ) -> Result<(), ApiError> {
        let (source, session_id) = caller.audit_fields();
        let summary = format!(
            "tool rules of {place} followed the bundle renamed from {}",
            self.renamed
        );
        let change = ConfigChange {
            entity_kind,
            entity_id,
            action,
            source,
            session_id,
            summary: &summary,
            prior_state: Some(prior),
            new_state: Some(new),
        };
        Ok(record_config_change(state, change).await?)
    }
}

/// Take the new names out again. They stand for no bundle, so a rule that
/// keeps one still covers the tools it did.
async fn put_back(state: &AppState, files: &[RuleFile], definitions: &[RuleDefinition]) {
    for file in files {
        if let Err(error) = write_lists(file, &file.both, &file.now).await {
            tracing::warn!(path = %file.path.display(), %error, "tool rules still name a bundle whose new name was not saved");
        }
    }
    for definition in definitions {
        let now = definition.stored.permissions();
        if let Err(error) = definition.write(state, now).await {
            tracing::warn!(definition = %definition.stored.name(), %error, "tool rules still name a bundle whose new name was not saved");
        }
    }
}

/// Change the rule lists of a file somebody wrote, leaving its comments and
/// the rest of its text alone. A list changed since it was read is left.
async fn write_lists(
    file: &RuleFile,
    read: &PartialToolPermissionConfig,
    next: &PartialToolPermissionConfig,
) -> Result<(), ApiError> {
    if read == next {
        return Ok(());
    }
    let edited = edited_lists(file, read, next).await?;
    crate::settings::write_config_atomically(&file.path, &edited).await
}

async fn edited_lists(
    file: &RuleFile,
    read: &PartialToolPermissionConfig,
    next: &PartialToolPermissionConfig,
) -> Result<String, ApiError> {
    use toml_edit::{DocumentMut, Item, Value as Entry};
    let path = &file.path;
    let failed = |error: &dyn std::fmt::Display| {
        ApiError::validation(format!("Could not change {}: {error}", path.display()))
    };
    #[cfg(test)]
    crate::settings::config_write_pause::wait(path).await;
    let text = tokio::fs::read_to_string(path)
        .await
        .map_err(|error| failed(&error))?;
    let mut document: DocumentMut = text
        .parse()
        .map_err(|error: toml_edit::TomlError| failed(&error))?;
    for (list, read, next) in [
        ("allow", &read.allow, &next.allow),
        ("deny", &read.deny, &next.deny),
    ] {
        let (Some(read), Some(next)) = (read, next) else {
            continue;
        };
        if read == next {
            continue;
        }
        let array = document
            .get_mut("tools")
            .and_then(Item::as_table_like_mut)
            .and_then(|tools| tools.get_mut(list))
            .and_then(Item::as_array_mut)
            .filter(|array| {
                array.len() == read.len()
                    && array
                        .iter()
                        .zip(read)
                        .all(|(entry, name)| entry.as_str() == Some(name))
            })
            .ok_or_else(|| {
                failed(&format!(
                    "its tools.{list} rule changed during the save. Try again"
                ))
            })?;
        array.retain(|entry| {
            entry
                .as_str()
                .is_some_and(|name| next.iter().any(|kept| kept == name))
        });
        for (at, name) in next.iter().enumerate() {
            if array.get(at).and_then(Entry::as_str) == Some(name) {
                continue;
            }
            // Laid out like the name before it, so that a list with one
            // entry to a line stays one.
            let mut entry = Entry::from(name.as_str());
            if let Some(beside) = at.checked_sub(1).and_then(|before| array.get(before)) {
                *entry.decor_mut() = beside.decor().clone();
            }
            array.insert_formatted(at, entry);
        }
    }
    let edited = document.to_string();
    swage_config::validation::parse_and_validate_at_level(&edited, path, &file.level)
        .map_err(crate::scope_config::invalid_file)?;
    Ok(edited)
}
