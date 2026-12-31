//! Which resource each route belongs to.
//!
//! Every manifest route that changes something is in exactly one of five
//! places, and the tests here hold the manifest to that: a resource in
//! [`RESOURCES`], whose tool offers it to an allowed agent;
//! [`SERVED_BY_A_SIBLING`], where a sibling route in a resource makes the
//! same change in a shape an agent can call; [`NOT_A_PERSONS_CHANGE`] or
//! [`THE_PERSONS_ALONE`], each with the reason; or [`WITHOUT_A_RESOURCE`].
//! What an agent may not decide for itself waits for the person's yes, so
//! none is kept from agents but what is itself the person's answer.
//! A route added to the manifest therefore cannot be left out unnoticed.

use super::ResourceRoutes;

/// Every resource whose tool is made from its routes.
pub(super) const RESOURCES: &[ResourceRoutes] = &[
    super::channel::CHANNEL,
    super::conversation::CONVERSATION,
    super::conversation_turn::CONVERSATION_TURN,
    super::pending_question::PENDING_QUESTION,
    super::recovery_export::RECOVERY_EXPORT,
    super::remembered_answer::REMEMBERED_ANSWER,
    super::secret::SECRET,
    super::settings::SETTINGS,
    super::skill::SKILL,
    super::surface::SURFACE,
    super::topic::TOPIC,
    super::turn_graph::TURN_GRAPH,
    super::workflow::WORKFLOW,
    super::workflow_question::WORKFLOW_QUESTION,
];

/// Routes whose change an agent makes through a sibling route, each with
/// the sibling's operation: the route suits a screen and not an agent, as a
/// save of a whole document does, which would have an agent restate every
/// setting it does not mean to change.
#[cfg(test)]
const SERVED_BY_A_SIBLING: &[(&str, &str)] = &[("save_settings", "change_settings")];

/// Routes that change nothing a person changes by hand, each with why: a
/// client's own plumbing, which no agent acts through.
#[cfg(test)]
const NOT_A_PERSONS_CHANGE: &[(&str, &str)] = &[
    (
        "preview_plugin_controls",
        "Reading a package for the install form changes nothing.",
    ),
    (
        "select_web_actions",
        "A page records the session's configured choices when it loads its controls. \
         No action is invoked and the page supplies no choices.",
    ),
    (
        "pair_client",
        "A client on another machine redeems a pairing code for its own token. \
         The code is the person's to issue, with `issue_pairing_code`.",
    ),
];

/// What the person says or does in answer to an agent, which no agent does
/// for them, each with why. None is owed a resource, and none may be reached
/// through a tool written by hand either.
#[cfg(test)]
const THE_PERSONS_ALONE: &[(&str, &str)] = &[
    (
        "respond_to_agent_question",
        "It is the person's answer to an agent that asked them something, which no agent gives.",
    ),
    (
        "answer_setup",
        "A new install asks the person how its agents run, and an agent's \
         answer would leave them unasked.",
    ),
    (
        "store_requested_login",
        "The person enters the login in a box of Swage's own so that no model has it. \
         An agent with the value in hand stores it with `create_secret`.",
    ),
    (
        "allow_stored_login",
        "Which agents may use a login is the person's to say, and this opens one to an agent \
         that asked for it.",
    ),
    (
        "decline_login_request",
        "It is the person's answer to an agent that asked them for a login.",
    ),
    (
        "open_browser_page",
        "The person takes the browser to do what is theirs alone, such as signing in. \
         An agent has its own browser tools.",
    ),
    (
        "use_browser_page",
        "What the person does on a page they have taken, whose agent sees nothing of it.",
    ),
    (
        "close_browser_page",
        "Only the person using a page can say that they are done with it.",
    ),
];

/// Changing routes no resource here calls. A person can make each of these
/// changes, so each is owed a resource. Some are open to an agent through a
/// tool written by hand over the route's service (`security_settings`,
/// `plugin_package`, `plugin_settings`, `memory` and others); the rest no
/// agent reaches.
#[cfg(test)]
const WITHOUT_A_RESOURCE: &[&str] = &[
    // These routes act as the signed-in person. Agents go through
    // workflow_control with a board grant and their own attribution.
    "post_workflow_board",
    "follow_workflow_discussion",
    "apply_memory_instruction",
    "install_plugin",
    "remove_plugin",
    "set_plugin_enablement",
    "set_plugin_secret_binding",
    "save_plugin_settings_section",
    "issue_pairing_code",
    "save_install_security_settings",
    "save_topic_security_settings",
    // A draft provider names its key by environment variable or stored
    // secret, and its endpoint by URL, so listing its models would send a
    // credential the agent was never given wherever it chose.
    "discover_draft_provider_models",
    // Only a Codex provider's sign-in is made and ended through Swage, by a
    // person in Settings → Providers. These belong to `settings`, beside
    // `get_provider_sign_in_state`, once its description says how an agent
    // hands a started sign-in to the person who finishes it.
    "start_provider_sign_in",
    "sign_out_provider",
];

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use swage_protocol::client::routes::routes;
    use swage_tool::tool::Tool;

    use super::super::{ResourceTool, reads};
    use super::*;

    /// Where each catalogued operation is placed, by its name.
    fn placements() -> BTreeMap<&'static str, Vec<&'static str>> {
        let mut placed: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for resource in RESOURCES {
            for operation in resource.operations {
                placed
                    .entry(operation)
                    .or_default()
                    .push(resource.resource.kind());
            }
        }
        for (operation, _) in SERVED_BY_A_SIBLING {
            placed
                .entry(operation)
                .or_default()
                .push("SERVED_BY_A_SIBLING");
        }
        for (operation, _) in NOT_A_PERSONS_CHANGE {
            placed
                .entry(operation)
                .or_default()
                .push("NOT_A_PERSONS_CHANGE");
        }
        for (operation, _) in THE_PERSONS_ALONE {
            placed
                .entry(operation)
                .or_default()
                .push("THE_PERSONS_ALONE");
        }
        for operation in WITHOUT_A_RESOURCE {
            placed
                .entry(operation)
                .or_default()
                .push("WITHOUT_A_RESOURCE");
        }
        placed
    }

    #[test]
    fn every_catalogued_operation_is_a_manifest_route_placed_once() {
        let manifest = routes();
        for (operation, places) in placements() {
            assert!(
                manifest.iter().any(|route| route.operation_id == operation),
                "{operation} is catalogued under {places:?} and is not in the client manifest"
            );
            assert_eq!(
                places.len(),
                1,
                "{operation} is catalogued more than once: {places:?}"
            );
        }
    }

    // A misspelt or shadowed reading could silently return the full document.
    #[test]
    fn each_reading_belongs_to_one_offered_operation() {
        let mut seen = std::collections::BTreeSet::new();
        for reading in super::super::reading::READINGS {
            let id = reading.operation;
            assert!(seen.insert(id), "two readings for {id}");
            assert!(
                RESOURCES
                    .iter()
                    .any(|resource| resource.operations.contains(&id)),
                "no resource offers {id}"
            );
        }
    }

    #[test]
    fn every_sibling_is_an_operation_of_a_resource() {
        for (route, sibling) in SERVED_BY_A_SIBLING {
            assert!(
                RESOURCES
                    .iter()
                    .any(|resource| resource.operations.contains(sibling)),
                "{route} is served by {sibling}, which no resource offers"
            );
        }
    }

    #[test]
    fn every_route_that_changes_something_is_catalogued() {
        let placed = placements();
        for route in routes().iter().filter(|route| !reads(route)) {
            assert!(
                placed.contains_key(route.operation_id),
                "{} changes something and is in no resource: add it to the resource whose \
                 screen calls it, say in NOT_A_PERSONS_CHANGE why no person makes this change, or in \
                 THE_PERSONS_ALONE why no agent makes it for them",
                route.operation_id
            );
        }
    }

    /// What [`crate::stand_in`] asks of a resource before any handler
    /// runs: every change it makes waits for the person's yes.
    #[test]
    fn a_resource_that_stands_in_for_the_person_is_asked_about_each_change() {
        let manifest = routes();
        for resource in RESOURCES {
            let kind = resource.resource.kind();
            if !swage_tool::configuration::STAND_INS.contains(&resource.resource) {
                continue;
            }
            let tool = ResourceTool::new(resource, &manifest);
            for route in tool
                .operations
                .iter()
                .map(|op| &op.route)
                .filter(|route| !reads(route))
            {
                assert_eq!(
                    tool.effect(&serde_json::json!({ "operation": route.operation_id })),
                    swage_tool::session_policy::CallEffect::Admit,
                    "{kind}: {} changes something and is not in `admits`",
                    route.operation_id
                );
            }
        }
    }

    #[test]
    fn every_resource_makes_a_tool_that_lists_its_operations() {
        let manifest = routes();
        for resource in RESOURCES {
            let tool = ResourceTool::new(resource, &manifest);
            let parameters = tool.parameters();
            let listed = swage_core::action_argument::listed_actions(
                &parameters,
                tool.approval_action_argument().expect("asked by operation"),
            )
            .expect("the schema lists the operations");
            for operation in resource.operations {
                assert!(listed.contains(operation), "{operation}");
                assert!(
                    tool.description().contains(&format!("`{operation}`")),
                    "{operation} has no line in the description"
                );
            }
        }
    }

    /// The line an operation has in the description names what its `path`
    /// and `query` take, so neither has to be guessed or asked for.
    #[test]
    fn an_operations_line_names_the_values_it_takes() {
        let manifest = routes();
        for resource in RESOURCES {
            let tool = ResourceTool::new(resource, &manifest);
            for op in &tool.operations {
                let route = &op.route;
                let start = format!("- `{}`", route.operation_id);
                let line = tool
                    .description()
                    .lines()
                    .find(|line| line.starts_with(&start))
                    .expect("a line for the operation");
                let path = route.path_parameters.iter().map(|given| given.name);
                let query = route.query_parameters.iter().map(|given| &*given.name);
                for (part, names) in [
                    ("Path: ", path.collect::<Vec<_>>()),
                    ("Query: ", query.collect()),
                ] {
                    let listed = line.split(part).nth(1).unwrap_or_default();
                    let listed = listed.split('.').next().unwrap_or_default();
                    for name in names {
                        assert!(
                            listed.contains(&format!("`{name}`")),
                            "{part}{name}: {line}"
                        );
                    }
                }
            }
        }
    }
}
