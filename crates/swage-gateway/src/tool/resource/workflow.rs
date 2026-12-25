//! Workflow runs, as Activity and a run's page show, stop and resume them,
//! with the saved workflows they are started from.

use swage_tool::configuration;
use swage_tool::tool::AboutOtherTools;

use super::ResourceRoutes;

pub(super) const WORKFLOW: ResourceRoutes = ResourceRoutes {
    resource: configuration::WORKFLOW,
    about: "Read a topic's saved workflows with their scripts, and read, stop or resume its \
        workflow runs, in any session. A workflow is a script that runs agents \
        and tools in steps and records each step in its run's journal; a run that is waiting \
        for time to pass or for an event is still a run, and is stopped like a running one.\n\n\
        It applies when the person asks what workflows a topic keeps or what one's script \
        says, asks how a run went or why it stopped, or asks for a run to be stopped or an \
        interrupted run to be resumed. Saving or changing a workflow is `workflow_save`'s, \
        starting one is `workflow_run`'s. Answering a run that is waiting is \
        `workflow_hold`'s or `run_event_post`'s in this session's topic, and \
        `workflow_question`'s in any topic, in the person's place. Before changing a saved workflow, read its script here and save it \
        whole with the change made, so that nothing the person did not mention is lost. A \
        workflow carried by a skill or shipped with Swage cannot be changed in place; saving \
        under its name gives the topic its own copy.\n\n\
        Stopping a run ends it and every worker it started, and cannot be undone. Only a run \
        whose state is `interrupted` can be resumed: it continues from its journal, without \
        repeating the steps already recorded there.",
    about_other_tools: &[AboutOtherTools {
        tools: &["workflow_question"],
        text: ", and \
        `workflow_question`'s in any topic, in the person's place",
    }],
    operations: &[
        "list_workflow_scripts",
        "get_workflow_script",
        "list_workflow_runs",
        "get_workflow_run",
        "cancel_workflow_run",
        "resume_workflow_run",
    ],
    admits: &[],
    limits: |_, _| false,
};

#[cfg(test)]
mod tests;
