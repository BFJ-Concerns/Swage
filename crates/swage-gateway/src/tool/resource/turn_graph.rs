//! The turn graph, as Settings → Turn graph reads and changes it.

use swage_tool::configuration;

use super::ResourceRoutes;

pub(super) const TURN_GRAPH: ResourceRoutes = ResourceRoutes {
    resource: configuration::TURN_GRAPH,
    about: "Read or change the turn graph: the declaration of what runs at each step of every \
        turn in this installation. A turn passes through fixed steps in a fixed order \
        (assembling the model's context, summarising history that has grown too long, calling \
        the model, running its tool calls, writing memory, judging a request the session's \
        grants do not cover), and the graph names what serves each one: Swage's own \
        implementation, an installed plugin, or for some steps a saved workflow. It also names \
        the plugin hooks attached at points in a turn, and branches, which run beside a step \
        and are recorded without being served.\n\n\
        The graph is kept as numbered revisions, and one of them serves. Proposing a graph \
        records it as the next revision whether or not it is valid. A valid one starts serving \
        at once, for every session. An invalid one is recorded as failed with the reason, and \
        the revision that served before goes on serving. Putting \
        an earlier revision back into service checks it again against what is installed now. \
        No revision is ever edited or removed, so the way back from a change is to put the \
        earlier revision into service again.\n\n\
        It applies when the person asks what a turn does at a step, which plugin serves one, \
        or what changed between two revisions, or asks for a step to be served by something \
        else, a hook to be attached or removed, or an earlier graph to be restored. A proposal \
        carries the whole graph and not an edit to it, so read the graph that serves and \
        propose it again with the one change made. A step can be served only by a plugin that \
        is installed and switched on, which is `plugin_package`'s to do, or by a workflow \
        already saved, which is `workflow_save`'s.",
    operations: &[
        "get_turn_graph",
        "get_turn_graph_revision",
        "diff_turn_graph",
        "propose_turn_graph",
        "activate_turn_graph_revision",
    ],
    admits: &[],
};
