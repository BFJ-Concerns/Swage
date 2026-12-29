//! The skills an agent can load, as Settings → Skills and Commands list
//! them and switch them on or off.

use swage_tool::configuration;

use super::ResourceRoutes;

pub(super) const SKILL: ResourceRoutes = ResourceRoutes {
    resource: configuration::SKILL,
    about: "Read the skills agents can load, and switch one on or off for this installation. A \
        skill is a set of instructions an agent loads when a task calls for it. Use it \
        when the person asks which skills there are or what one does, or wants one \
        switched on or off.\n\n\
        A skill that is on is offered, with its slash command, to every turn that can \
        reach it: one Swage ships or the installation holds in every topic, a topic's own \
        in that topic, an agent's own to that agent. A switch applies in every topic at \
        once, this turn's later calls included. Some that Swage ships start off because \
        few people need them. `list_skills` leaves out skills only an agent has unless \
        `agent_id` names the agent or `every_agent` is true, which names those agents in \
        `agents`.",
    about_other_tools: &[],
    operations: &["list_skills", "switch_skill"],
    admits: &[],
    limits: |_, _| false,
};
