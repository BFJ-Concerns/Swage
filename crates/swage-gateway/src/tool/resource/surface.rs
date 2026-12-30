//! Surfaces and the shared library, as the surfaces pane and the library
//! screen change them, in any session.

use swage_tool::configuration;

use super::ResourceRoutes;

pub(super) const SURFACE: ResourceRoutes = ResourceRoutes {
    resource: configuration::SURFACE,
    // Kept only for calls saved under the old name.
    about: "",
    about_other_tools: &[],
    operations: &[
        "list_surfaces",
        "get_surface",
        "create_surface",
        "rename_surface",
        "write_surface_module",
        "delete_surface_module",
        "restore_surface_module",
        "move_surface_module",
        "create_surface_annotation",
        "update_surface_annotation",
        "delete_surface_annotation",
        "restore_surface_annotation",
        "resolve_surface_annotation",
        "save_surface_to_library",
        "list_library",
        "get_library_entry",
        "update_library_entry",
        "delete_library_entry",
    ],
    admits: &[],
    limits: |_, _| false,
};

#[cfg(test)]
mod tests;
