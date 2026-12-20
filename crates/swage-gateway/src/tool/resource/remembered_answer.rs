//! The answers the installation remembers, as Settings → Security lists
//! them and forgets one.

use swage_tool::configuration;

use super::ResourceRoutes;

pub(super) const REMEMBERED_ANSWER: ResourceRoutes = ResourceRoutes {
    resource: configuration::REMEMBERED_ANSWER,
    about: "Read the answers this installation remembers, and forget one. A remembered answer \
        is an allowing answer to a question, such as a tool call, a folder, a site or running \
        without the sandbox, kept so that the same question is not asked again: for one \
        conversation, for every conversation in a topic, or everywhere. Forgetting one means \
        the question is asked again the next time; nothing already done is undone.\n\n\
        `list_remembered_answers` returns every answer, and `list_topic_remembered_answers` \
        those of one topic and its conversations, each with what it allows (`subject`) and \
        where (`remembered_for`).\n\n\
        It applies when the person asks what has been allowed without asking them, or asks \
        for something allowed that way to be asked about again. Answering a question that is \
        waiting is `pending_question`'s.",
    operations: &[
        "list_remembered_answers",
        "list_topic_remembered_answers",
        "forget_remembered_answer",
    ],
    admits: &[],
};

#[cfg(test)]
mod tests;
