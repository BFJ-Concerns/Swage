//! A bundle rename reaches into files the Tools page does not own.
//! Check the proposed rules before publishing anything, both as they will
//! run now and as they will read after a restart.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use swage_config::ToolPermissionConfig as Rules;
use swage_protocol::client::runtime_settings::PartialToolPermissionConfig;
use swage_tool::permission::{allows_name, denies_name};

use super::{choices, scope_files};
use crate::error::ApiError;
use crate::state::AppState;

type Bundles = BTreeMap<String, Vec<String>>;

/// The draft gives us the resulting table. A name present on both
/// sides may have been reused, even in a swap where no key disappears.
/// Independent membership edits can still merge in place.
fn affected_bundles(read: &Bundles, edited: &Bundles) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    // A new or missing name always needs checking. For names still
    // present, include both ends of each possible transfer of a tool.
    let mut removed_memberships = BTreeSet::new();
    let mut losses: BTreeMap<&str, Vec<&String>> = BTreeMap::new();
    for (name, members) in read {
        let next = edited.get(name);
        if next == Some(members) {
            continue;
        }
        if next.is_none() {
            names.insert(name.clone());
            removed_memberships.insert(BTreeSet::from_iter(members));
        }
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
        // A smaller bundle can take over a name without bringing it
        // any new tools. Compare whole sets too, including an empty one.
        if prior.is_none()
            || (!removed_memberships.is_empty()
                && removed_memberships.contains(&BTreeSet::from_iter(members)))
        {
            names.insert(name.clone());
        }
        for tool in members {
            if prior.is_none_or(|tools| !tools.contains(tool))
                && let Some(sources) = losses.get(tool.as_str())
            {
                names.insert(name.clone());
                names.extend(sources.iter().copied().cloned());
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
    for name in affected_bundles(read, edited) {
        if read.get(&name) != held.get(&name) {
            return Err(ApiError::conflict(format!(
                "Bundle '{name}' changed elsewhere. Nothing was saved. Reload Settings and check its tools before renaming or removing it."
            )));
        }
    }
    Ok(())
}

/// Hold the plugin catalogue used to check a rename until the write.
pub(super) async fn check_tool_rules(
    state: &AppState,
    before: &Rules,
    next: &Rules,
    file: &Rules,
    written: &Rules,
) -> Result<Option<tokio::sync::OwnedMutexGuard<()>>, ApiError> {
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
    check_bundle_edits(&before.bundles, &next.bundles, &file.bundles)?;
    let names = affected_bundles(&before.bundles, &next.bundles);
    if names.is_empty() {
        return Ok(None);
    }
    let catalogue = state.plugins.hold_installs().await;
    let tools = choices::rule_tool_names(state).await?;
    let root = &state.config_root;
    let install = super::global_config_path(root);
    let check = |layers: &[(PathBuf, PartialToolPermissionConfig)]| {
        let files = RuleFiles {
            install: &install,
            stored: file,
            layers,
        };
        let overlay = layers.iter().fold(
            PartialToolPermissionConfig::default(),
            |merged, (_, rules)| merged.overlay(rules.clone()),
        );
        let scoped = |rules: &Rules| {
            PartialToolPermissionConfig::from(rules.clone())
                .overlay(overlay.clone())
                .resolve()
        };
        check_scope(&files, &scoped(before), &scoped(next), &names, &tools)?;
        if before != file || next != written {
            check_scope(&files, &scoped(file), &scoped(written), &names, &tools)?;
        }
        Ok::<_, ApiError>(())
    };
    check(&[])?;
    for layer in scope_files::scope_layers(root) {
        // Overlay only the permissions. A topic's model catalogue may
        // rely on an agent layer which has no part in the topic's rules.
        let mut layers = Vec::new();
        for (level, directory) in
            swage_config::configuration_hierarchy(root, &layer.scope, layer.agent.as_deref())
                .into_iter()
                .skip(1)
        {
            let path = directory.join("config.toml");
            if let Some(tools) = crate::scope_config::read_partial(&path, &level)
                .await?
                .runtime
                .tools
            {
                layers.push((path, tools.permissions));
            }
        }
        check(&layers)?;
    }
    Ok(Some(catalogue))
}

/// Bundles merge by name, but each rule list comes from the innermost
/// file that explicitly sets it. Keep that file distinct from the one
/// whose bundle makes an inherited rule change meaning.
struct RuleFiles<'a> {
    install: &'a Path,
    stored: &'a Rules,
    layers: &'a [(PathBuf, PartialToolPermissionConfig)],
}

impl RuleFiles<'_> {
    fn refuse(
        &self,
        field: &str,
        sets: fn(&PartialToolPermissionConfig) -> bool,
        in_install_file: bool,
        page: &str,
        labels: &[&str],
    ) -> ApiError {
        let source = self
            .layers
            .iter()
            .rev()
            .find(|(_, rules)| sets(rules))
            .map(|(path, _)| path.as_path());
        // An edit waiting for restart may already have removed the
        // running rule from the installation file.
        let location = match source {
            Some(path) => path.display().to_string(),
            None if in_install_file => self.install.display().to_string(),
            None => page.to_owned(),
        };
        let mut conflict = String::new();
        if let Some((path, rules)) = self.layers.last()
            && Some(path.as_path()) != source
            && let Some(bundles) = &rules.bundles
            && let Some(name) = labels.iter().find(|name| bundles.contains_key(**name))
        {
            conflict = format!(" Bundle '{name}' is defined in {}.", path.display());
        }
        let labels = labels.join(", ");
        ApiError::validation(format!(
            "The tools.{field} rule in {location} would cover different tools ({labels}).{conflict} Change the rule first or choose another bundle name. Nothing was saved."
        ))
    }
}

fn check_scope(
    files: &RuleFiles<'_>,
    before: &Rules,
    after: &Rules,
    names: &BTreeSet<String>,
    tools: &BTreeSet<String>,
) -> Result<(), ApiError> {
    let refuse = |field: &str,
                  sets: fn(&PartialToolPermissionConfig) -> bool,
                  first: &[String],
                  second: &[String],
                  stored: &[String]| {
        let labels = names
            .iter()
            .filter(|name| first.contains(name) || second.contains(name))
            .map(String::as_str)
            .collect::<Vec<_>>();
        let in_file = first
            .iter()
            .any(|name| names.contains(name) && stored.contains(name));
        files.refuse(field, sets, in_file, "Settings → Tools", &labels)
    };
    // Approval rules are saved separately. Neither losing their bundle
    // nor acquiring a new one can be part of an edit here.
    for entry in &before.require_approval {
        let name = entry.tool_name();
        if names.contains(name) && before.bundles.get(name) != after.bundles.get(name) {
            return Err(files.refuse(
                "require_approval",
                |rules| rules.require_approval.is_some(),
                files
                    .stored
                    .require_approval
                    .iter()
                    .any(|entry| entry.tool_name() == name),
                "Settings → Security",
                &[name],
            ));
        }
    }
    // Only the affected rules are moving. Keep literal members even
    // when their tools are unavailable, and count a label as a tool in
    // its own right when the installation knows that tool.
    // When only adding bundles, a new grant for a new name is an
    // explicit choice. Existing rules still need protection if a draft
    // restored the old name and kept the destination as well.
    let additions_only = names.iter().all(|name| !before.bundles.contains_key(name));
    let affected = |rules: &Rules| {
        let mut rules = rules.clone();
        rules.allow.retain(|name| {
            names.contains(name) && (!additions_only || before.allow.contains(name))
        });
        rules
            .deny
            .retain(|name| names.contains(name) && (!additions_only || before.deny.contains(name)));
        crate::turn::expanded_permissions(&rules, &rules, tools)
    };
    let prior = affected(before);
    let next = affected(after);
    for name in names {
        let members = before
            .bundles
            .get(name)
            .into_iter()
            .chain(after.bundles.get(name))
            .flatten();
        for tool in members.chain(tools.get(name)) {
            let allows = |list: &[String]| allows_name(list, tool, |_| false);
            let denies = |list: &[String]| denies_name(list, tool, |_| false);
            if allows(&prior.allow) != allows(&next.allow) {
                return Err(refuse(
                    "allow",
                    |rules| rules.allow.is_some(),
                    &before.allow,
                    &after.allow,
                    &files.stored.allow,
                ));
            }
            if denies(&prior.deny) != denies(&next.deny) {
                return Err(refuse(
                    "deny",
                    |rules| rules.deny.is_some(),
                    &before.deny,
                    &after.deny,
                    &files.stored.deny,
                ));
            }
        }
    }
    Ok(())
}
