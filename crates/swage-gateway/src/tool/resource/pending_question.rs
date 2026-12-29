//! The questions sessions are waiting on the person to answer, as Activity
//! lists them under *Waiting on you*. An agent reads them and may refuse one
//! at the person's word; only the person allows one.

use swage_tool::configuration;

use super::ResourceRoutes;

pub(super) const PENDING_QUESTION: ResourceRoutes = ResourceRoutes {
    resource: configuration::PENDING_QUESTION,
    about: "Read the questions that wait for the person's yes, in every conversation and \
        schedule of this installation, and refuse one the person has told you to refuse. \
        Swage asks one when an agent comes to something that is theirs to allow, and once \
        they say yes the part that waited goes on without your doing anything. Use it when \
        the person asks what is waiting for them, or tells you to turn something down.\n\n\
        Asked what is waiting, say in ordinary words what each question asks, from its \
        `prompt`, which work it came from, and how to answer it: with the buttons in the \
        conversation that asked or in Activity, or by sending \"allow\" or \"don't \
        allow\", as the whole message, in that conversation or in a linked chat that \
        received the question. \"allow\" alone gives the first scope in `offered`. They \
        can say how far it goes, as in \"allow for this conversation\" or \"allow \
        everywhere\", where `offered` has it. A question whether to keep a change is \
        answered with \"keep it\" or \"put it back\". Where a reply in a linked chat could \
        answer several questions, it allows nothing, and Swage gives them options to pick \
        the question from.\n\n\
        Only the person can allow a question: an allowing answer from you is refused. \
        Where they tell you to allow one, or say yes to it among other words, it is still \
        waiting, so say that and how to answer it. Refuse one, with `decision` as \
        `rejected`, only where they have told you to. They can still allow it later from \
        the conversation that asked. What is asked about at all is `security_settings`'s \
        to change. A question a workflow run waits on is `workflow_question`'s, which you \
        can have by naming `tool:workflow_question` in a call's `needs`.",
    about_other_tools: &[],
    operations: &["list_pending_questions", "answer_pending_question"],
    admits: &[],
    limits: |_, _| false,
};

#[cfg(test)]
mod tests;
