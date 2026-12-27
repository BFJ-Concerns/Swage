//! A bundle rename reaches into files the Tools page does not own.
//! Check the proposed rules before publishing anything, both as they will
//! run now and as they will read after a restart.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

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
    let mut names: BTreeSet<_> = read
        .keys()
        .chain(edited.keys())
        .filter(|name| read.get(*name) != edited.get(*name))
        .cloned()
        .collect();
    if read.keys().eq(edited.keys()) {
        // With no name added or removed, a rename can only have moved
        // tools between existing names. Check for that in both directions.
        let removed: BTreeSet<_> = names
            .iter()
            .flat_map(|name| {
                read[name]
                    .iter()
                    .filter(|tool| !edited[name].contains(tool))
            })
            .collect();
        let moved = names.iter().any(|name| {
            edited[name]
                .iter()
                .any(|tool| removed.contains(tool) && !read[name].contains(tool))
        });
        if !moved {
            names.clear();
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
    let names = affected_bundles(&before.bundles, &next.bundles);
    if names.is_empty() {
        return Ok(None);
    }
    check_bundle_edits(&before.bundles, &next.bundles, &file.bundles)?;
    let catalogue = state.plugins.hold_installs().await;
    let tools = choices::rule_tool_names(state).await?;
    let root = &state.config_root;
    let check = |path: &Path, overlay: PartialToolPermissionConfig| {
        let scoped = |rules: &Rules| {
            PartialToolPermissionConfig::from(rules.clone())
                .overlay(overlay.clone())
                .resolve()
        };
        check_scope(path, &scoped(before), &scoped(next), &names, &tools)?;
        if before != file || next != written {
            check_scope(path, &scoped(file), &scoped(written), &names, &tools)?;
        }
        Ok::<_, ApiError>(())
    };
    check(
        &root.join("config.toml"),
        PartialToolPermissionConfig::default(),
    )?;
    for layer in scope_files::scope_layers(root) {
        // Overlay only the permissions. A topic's model catalogue may
        // rely on an agent layer which has no part in the topic's rules.
        let mut permissions = PartialToolPermissionConfig::default();
        let mut path = root.join("config.toml");
        for (level, directory) in
            swage_config::configuration_hierarchy(root, &layer.scope, layer.agent.as_deref())
                .into_iter()
                .skip(1)
        {
            path = directory.join("config.toml");
            if let Some(tools) = crate::scope_config::read_partial(&path, &level)
                .await?
                .runtime
                .tools
            {
                permissions = permissions.overlay(tools.permissions);
            }
        }
        check(&path, permissions)?;
    }
    Ok(Some(catalogue))
}

fn check_scope(
    path: &Path,
    before: &Rules,
    after: &Rules,
    names: &BTreeSet<String>,
    tools: &BTreeSet<String>,
) -> Result<(), ApiError> {
    let refuse = |field: &str, first: &[String], second: &[String]| {
        let labels = names
            .iter()
            .filter(|name| first.contains(name) || second.contains(name))
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        ApiError::validation(format!(
            "The tools.{field} rule in {} would cover different tools ({labels}). Change the rule first or choose another bundle name. Nothing was saved.",
            path.display()
        ))
    };
    // Approval rules are saved separately. Neither losing their bundle
    // nor acquiring a new one can be part of an edit here.
    for entry in &before.require_approval {
        let name = entry.tool_name();
        if names.contains(name) && before.bundles.get(name) != after.bundles.get(name) {
            return Err(ApiError::validation(format!(
                "The tools.require_approval rule for '{name}' in {} would cover different tools. Change it in Settings → Security or in the file first. Nothing was saved.",
                path.display()
            )));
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
                return Err(refuse("allow", &before.allow, &after.allow));
            }
            if denies(&prior.deny) != denies(&next.deny) {
                return Err(refuse("deny", &before.deny, &after.deny));
            }
        }
    }
    Ok(())
}
