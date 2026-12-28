//! The answers the installation remembers, as Settings → Security lists
//! them and forgets one.

use swage_tool::configuration;
use swage_tool::tool::AboutOtherTools;

use super::ResourceRoutes;

pub(super) const REMEMBERED_ANSWER: ResourceRoutes = ResourceRoutes {
    resource: configuration::REMEMBERED_ANSWER,
    about: "Read the answers this installation remembers, and forget one. A remembered answer \
        is an allowing answer to a question, such as whether a tool may be called, a folder \
        or a site reached, or a conversation run without the sandbox, kept so that the same \
        question is not asked again: in one conversation, in every conversation of a topic, \
        or everywhere.\n\n\
        `list_remembered_answers` returns every answer. `list_topic_remembered_answers` \
        returns those kept for one topic and for each of its conversations, without the ones \
        kept everywhere. Each answer has its `id`, what it allows (`subject`), where \
        (`remembered_for`) and when it was given (`remembered_at`). One that an agent gave in \
        the person's place also names, in `leaves_out`, the conversations of that agent's own \
        work, whose questions it never answers.\n\n\
        `forget_remembered_answer` forgets the answer its `id` names. Swage then asks the \
        question again the next time it comes up, in every conversation the answer covered, \
        unless another remembered answer still covers it: the same thing allowed more widely, \
        for the topic or everywhere, or a folder that holds the one asked about. So read the \
        answers first and look for others that allow the same thing; to have it asked about \
        again, forget each of them. An answer that also allows other things stops allowing \
        those too, so say so to the person before forgetting one. Forgetting undoes nothing: what was done while the answer stood stays done.\n\n\
        It applies when the person asks what Swage has stopped asking them about, or asks \
        for something to be asked about again. A question that is waiting now is read \
        with `pending_question`, and which things are asked about at all is \
        `security_settings`'s to change.",
    about_other_tools: &[AboutOtherTools {
        tools: &["pending_question", "security_settings"],
        text: " A question that is waiting now is read \
        with `pending_question`, and which things are asked about at all is \
        `security_settings`'s to change.",
    }],
    operations: &[
        "list_remembered_answers",
        "list_topic_remembered_answers",
        "forget_remembered_answer",
    ],
    admits: &[],
    limits: |_, _| false,
};

#[cfg(test)]
mod tests;
