//! Which resource each route belongs to.
//!
//! Every manifest route that changes something is in exactly one of three
//! places, and the tests here hold the manifest to that: a resource in
//! [`RESOURCES`], whose tool offers it to an allowed agent;
//! [`NOT_A_PERSONS_CHANGE`], with the reason; or [`WITHOUT_A_RESOURCE`].
//! A route added to the manifest therefore cannot be left out unnoticed.

use super::ResourceRoutes;

/// Every resource whose tool is made from its routes.
pub(super) const RESOURCES: &[ResourceRoutes] = &[super::turn_graph::TURN_GRAPH];

/// Routes that change nothing a person changes by hand, each with why: a
/// client's own plumbing, which no agent acts through.
#[cfg(test)]
const NOT_A_PERSONS_CHANGE: &[(&str, &str)] = &[(
    "pair_client",
    "A client on another machine redeems a pairing code for its own token. \
     The code is the person's to issue, with `issue_pairing_code`.",
)];

/// Changing routes no resource here calls. A person can make each of these
/// changes, so each is owed a resource. Some are open to an agent through a
/// tool written by hand over the route's service (`topic`,
/// `security_settings`, `plugin_settings` and others); the rest no agent
/// reaches.
#[cfg(test)]
const WITHOUT_A_RESOURCE: &[&str] = &[
    "create_channel_link_code",
    "create_topic",
    "set_default_agent",
    "update_topic",
    "delete_topic",
    "relink_topic_workspace",
    "create_conversation",
    "create_topic_session",
    "switch_permission_preset",
    "create_conversation_branch",
    "abandon_thread",
    "delete_conversation",
    "cancel_conversation_turn",
    "post_workflow_run_event",
    "cancel_workflow_run",
    "resume_workflow_run",
    "apply_memory_instruction",
    "install_plugin",
    "remove_plugin",
    "set_plugin_enablement",
    "set_plugin_secret_binding",
    "save_plugin_settings_section",
    "invoke_offered_reply_control",
    "invoke_reply_control",
    "create_surface",
    "delete_library_entry",
    "save_surface_to_library",
    "add_topic_default_surface",
    "remove_topic_default_surface",
    "rename_surface",
    "resolve_surface_annotation",
    "write_surface_module",
    "delete_surface_module",
    "move_surface_module",
    "create_surface_annotation",
    "update_surface_annotation",
    "delete_surface_annotation",
    "create_secret",
    "generate_secret",
    "rotate_secret",
    "revoke_secret",
    "restore_secret",
    "validate_secret",
    "save_settings",
    "issue_pairing_code",
    "save_install_security_settings",
    "save_topic_security_settings",
    "forget_remembered_answer",
    "discover_draft_provider_models",
    "describe_provider_capabilities",
    "start_provider_sign_in",
    "sign_out_provider",
    "restart_gateway",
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
        for (operation, _) in NOT_A_PERSONS_CHANGE {
            placed
                .entry(operation)
                .or_default()
                .push("NOT_A_PERSONS_CHANGE");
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

    #[test]
    fn every_route_that_changes_something_is_catalogued() {
        let placed = placements();
        for route in routes().iter().filter(|route| !reads(route)) {
            assert!(
                placed.contains_key(route.operation_id),
                "{} changes something and is in no resource: add it to the resource whose \
                 screen calls it, or say in NOT_A_PERSONS_CHANGE why no person makes this change",
                route.operation_id
            );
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
}
