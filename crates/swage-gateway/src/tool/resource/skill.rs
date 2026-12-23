//! The skills an agent can load, as Settings → Skills and Commands list
//! them and switch them on or off.

use swage_tool::configuration;

use super::ResourceRoutes;

pub(super) const SKILL: ResourceRoutes = ResourceRoutes {
    resource: configuration::SKILL,
    about: "Read the skills agents can load, and switch one on or off for this installation. A \
        skill is a set of instructions an agent loads when a task calls for it. Each skill \
        switched on is offered to every turn and can be started with its slash command; one \
        switched off is offered to no turn and has no command. Some skills Swage ships start \
        switched off because few people need them.\n\n\
        `list_skills` returns each skill with what it is for and whether it is switched on; \
        give `topic_id` in `query` to include the skills of that topic. A switch applies to \
        every topic, and to turns that start after it, not to this one.\n\n\
        It applies when the person asks which skills there are or what one does, or asks for a \
        skill to be switched on or off.",
    operations: &["list_skills", "switch_skill"],
    admits: &[],
};
