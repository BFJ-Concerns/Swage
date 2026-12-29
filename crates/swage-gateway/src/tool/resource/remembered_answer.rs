//! The answers the installation remembers, as Settings → Security lists
//! them and forgets one.

use swage_tool::configuration;
use swage_tool::tool::AboutOtherTools;

use super::ResourceRoutes;

pub(super) const REMEMBERED_ANSWER: ResourceRoutes = ResourceRoutes {
    resource: configuration::REMEMBERED_ANSWER,
    about: "Read the answers this installation remembers, and forget one. A remembered answer \
        is a yes, such as to a tool, a folder, a site or running without the sandbox, kept \
        so that the same question is not asked again in one conversation, in a topic or \
        anywhere. Use it when the person asks what Swage has stopped asking them about, or \
        wants to be asked about something again. A question that is waiting now is read \
        with `pending_question`. Which things are asked about at all is \
        `security_settings`'s to change.\n\n\
        To have something asked about again, read the answers first and forget each one \
        that allows it, including one that allows it more widely or allows a folder that \
        holds it. An answer that also allows other things stops allowing those too, so \
        tell the person before you forget it. What was done while an answer stood stays \
        done. `leaves_out` names conversations whose questions an answer never covers. The \
        answers of one topic are listed without those kept everywhere.",
    about_other_tools: &[
        AboutOtherTools {
            tools: &["pending_question"],
            text: " A question that is waiting now is read with `pending_question`.",
        },
        AboutOtherTools {
            tools: &["security_settings"],
            text: " Which things are asked about at all is `security_settings`'s to change.",
        },
    ],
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
