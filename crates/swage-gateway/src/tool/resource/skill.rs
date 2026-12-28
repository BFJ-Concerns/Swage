//! The skills an agent can load, as Settings → Skills and Commands list
//! them and switch them on or off.

use swage_tool::configuration;

use super::ResourceRoutes;

pub(super) const SKILL: ResourceRoutes = ResourceRoutes {
    resource: configuration::SKILL,
    about: "Read the skills agents can load, and switch one on or off for this installation. A \
        skill is a set of instructions an agent loads when a task calls for it. A skill that is \
        switched on is offered to the turns that can reach it, and can be started there with \
        its slash command: one Swage ships or the whole installation holds in every topic, one \
        a topic holds in that topic, and one an agent's own directory holds to that agent \
        alone. One switched off is offered to no turn and has no command. Some skills Swage \
        ships start switched off because few people need them.\n\n\
        `list_skills` returns each skill with what it is for and whether it is switched on; \
        in `query`, give `topic_id` to include the skills \
        of that topic, `agent_id` to include one agent's own, or `every_agent` true to include \
        every skill only an agent has, with those agents named in its `agents`. A switch \
        applies in every topic as soon as it is made, to the calls this turn makes after it as \
        well as to later turns.\n\n\
        It applies when the person asks which skills there are or what one does, or asks for a \
        skill to be switched on or off.",
    about_other_tools: &[],
    operations: &["list_skills", "switch_skill"],
    admits: &[],
    limits: |_, _| false,
};
