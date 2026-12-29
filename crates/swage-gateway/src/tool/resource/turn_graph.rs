//! The turn graph, as Settings → Turn graph reads and changes it.

use swage_tool::configuration;

use super::ResourceRoutes;

pub(super) const TURN_GRAPH: ResourceRoutes = ResourceRoutes {
    resource: configuration::TURN_GRAPH,
    about: "Read or change the turn graph: the declaration of what runs at each step of every \
        turn in this installation. The steps and their order are fixed: assembling the \
        model's context, summarising history that has grown too long, calling the model, \
        running its tool calls, writing memory, and judging a request the session's grants \
        do not cover. Swage serves each one unless the graph names an installed plugin for \
        the context, summarising, memory or judging, or a saved workflow for the \
        summarising. A plugin or a saved workflow can also run before or after any step \
        but the judge. The graph holds hooks too, which are plugins attached at points in \
        a turn, and branches, which run beside a step and are recorded without being \
        served.\n\n\
        Use it when the person asks what a turn does at a step, which plugin serves one or \
        what changed between revisions, or wants a step served by something else, a hook \
        attached or removed, or an earlier graph put back.\n\n\
        The graph is kept as numbered revisions, of which one serves and none is ever \
        edited or removed. To change it, propose the whole graph that serves with the one \
        change made. A valid proposal serves every session at once; an invalid one is \
        recorded with the reason, and the one before goes on serving. To undo a change, \
        activate the revision that served before it. Both take in `replaces` the number of \
        the revision serving when you read the graph (`active`).\n\n\
        A conflict means someone changed the graph after you read it, and nothing was \
        recorded. Read it again, see with `diff_turn_graph` what they changed, and make \
        your change in the graph that serves now: sending your first graph again would \
        undo theirs. Where the two cannot both stand, leave what serves in place, tell the \
        person what changed, and let them choose.",
    about_other_tools: &[],
    operations: &[
        "get_turn_graph",
        "get_turn_graph_revision",
        "diff_turn_graph",
        "propose_turn_graph",
        "activate_turn_graph_revision",
    ],
    admits: &["propose_turn_graph", "activate_turn_graph_revision"],
    limits: |_, _| false,
};
