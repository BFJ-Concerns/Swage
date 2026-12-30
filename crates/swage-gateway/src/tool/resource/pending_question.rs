//! The questions sessions are waiting on the person to answer, as Activity
//! lists them under *Waiting on you*. An agent reads them and may refuse one
//! at the person's word; only the person allows one.

use swage_tool::configuration;
use swage_tool::tool::AboutOtherTools;

use super::ResourceRoutes;

pub(super) const PENDING_QUESTION: ResourceRoutes = ResourceRoutes {
    resource: configuration::PENDING_QUESTION,
    about: "Read the questions that wait for the person's yes, in every conversation and \
        schedule of this installation, and refuse one the person has told you to refuse. Swage \
        puts such a question to them when an agent comes to something that is theirs to allow, \
        such as administrator rights, a private folder, a tool they want to be asked about, or \
        a change to how freely an agent works. The rest of the work goes on, and once they say \
        yes the part that waited is taken up again without your doing anything.\n\n\
        It applies when the person asks what is waiting for them, or tells you to turn \
        something down. Asked what is waiting, tell them what each question asks, in ordinary \
        words from its `prompt`, which work it came from, and how they can answer it — which \
        depends on `subject.kind`:\n\
        - `sign_in` (a step on a website only the person can take): cannot be allowed in words \
        — saying \"allow\" changes nothing. They open the page from the conversation that asked \
        or from Activity in Swage, or turn it down with \"not now\" (by button, or as the whole \
        message in that conversation or a linked chat that received it).\n\
        - `unrestricted` (confirming a switch to No limits): cannot be answered in words at \
        all, neither allowed nor refused in conversation or a linked chat. They confirm or \
        cancel it only in that conversation's Permissions control in Swage.\n\
        - `keep_change` (whether to keep a change an agent made, such as to the model or \
        voice): with its buttons in the conversation that asked or in Activity, or by saying or \
        typing \"keep it\" or \"put it back\" as the whole message in that conversation or a \
        linked chat that received it, rather than \"allow\" or \"don't allow\".\n\
        - Any other question (`unsandboxed` included): with the buttons in the conversation \
        that asked or in Activity, or by saying or typing \"allow\" or \"don't allow\" as the \
        whole message in that conversation or a linked chat that received the question. For one \
        question, \"allow\" alone gives the first scope in `offered`; they can name another \
        scope that `offered` includes, such as \"allow for this conversation\" or \"allow \
        everywhere\".\n\n\
        If a reply in a linked chat could answer several questions, it allows nothing and Swage \
        asks which one they mean: tell them to pick from the options Swage gives in that \
        chat.\n\n\
        Only the person can allow a question, and an allowing answer from you is refused. When \
        they tell you to allow one, or say yes to it among other words, it is still waiting: \
        say so, and tell them how to answer that kind of question as above. To refuse one, call \
        `answer_pending_question` with `decision` as `rejected`, and only for a question they \
        have told you to refuse.\n\n\
        A refused or expired question cannot be allowed later when `subject.kind` is `sign_in`, \
        `unrestricted`, `unsandboxed`, or `keep_change`, or when `owner` is a `reply_action`; \
        do not tell the person they can allow those after all. Any other refused or expired \
        question can be allowed later from the conversation that asked, or on the Schedules \
        page for a schedule's question (`schedule_id` is set).\n\n\
        What is asked about at all is changed with `security_settings`. A question that a \
        workflow run waits on is not among these. `workflow_inspect` shows those, and \
        `workflow_control` answers them.",
    about_other_tools: &[AboutOtherTools {
        tools: &["workflow_inspect", "workflow_control"],
        text: " `workflow_inspect` shows those, and \
        `workflow_control` answers them.",
    }],
    operations: &["list_pending_questions", "answer_pending_question"],
    admits: &[],
    limits: |_, _| false,
};

#[cfg(test)]
mod tests;
