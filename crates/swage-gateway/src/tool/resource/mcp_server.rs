//! Settings and the conversation reach the same handler with a RouteCaller.
//! Adding a command admits code for later turns. No command runs on save.

use super::ResourceRoutes;
use swage_tool::configuration;

pub(super) const MCP_SERVER: ResourceRoutes = ResourceRoutes {
    resource: configuration::MCP_SERVER,
    about: "",
    about_other_tools: &[],
    operations: &["add_mcp_server"],
    admits: &["add_mcp_server"],
};
