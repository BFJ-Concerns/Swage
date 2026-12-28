//! The questions sessions are waiting on the person to answer, as Activity
//! lists them under *Waiting on you*. An agent reads them and may refuse one
//! at the person's word; only the person allows one.

use swage_tool::configuration;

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
        words from its `prompt`, which work it came from, and how they can answer:\n\
        - with the buttons, in the conversation that asked or in Activity;\n\
        - by saying or typing \"allow\" or \"don't allow\" in the conversation that asked, or in \
        a linked chat that received the question. The answer must be the whole message.\n\
        If a reply could answer several questions in a linked chat, it allows nothing. \
        Swage asks which question they mean. Tell them to pick the question from the options \
        Swage gives them in that chat.\n\
        For one question, \"allow\" alone gives the first scope in `offered`. They can say \
        how far it goes, as in \"allow for this conversation\" or \"allow everywhere\", where \
        `offered` has it. A question whether to keep a change is answered with \"keep it\" or \
        \"put it back\".\n\n\
        Only the person can allow a question, and an allowing answer from you is refused. When \
        they tell you to allow one, or say yes to it among other words, it is still waiting: \
        say so, and tell them how to answer that question as above. To refuse one, call \
        `answer_pending_question` with `decision` as `rejected`, and only for a question they \
        have told you to refuse. They can allow a refused one later, from the conversation \
        that asked. What is asked about at all is changed with `security_settings`. A \
        question a workflow run is waiting on is answered with `workflow_question`.",
    about_other_tools: &[],
    operations: &["list_pending_questions", "answer_pending_question"],
    admits: &[],
    limits: |_, _| false,
};

#[cfg(test)]
mod tests;
