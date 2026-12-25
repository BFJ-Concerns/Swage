//! The questions sessions are waiting on the person to answer, as Activity
//! lists them under *Waiting on you*. An agent reads them and may refuse one
//! at the person's word; only the person allows one.

use swage_tool::configuration;

use super::ResourceRoutes;

pub(super) const PENDING_QUESTION: ResourceRoutes = ResourceRoutes {
    resource: configuration::PENDING_QUESTION,
    about: "Read the questions that conversations in this installation are waiting on the \
        person to answer, and refuse one the person has told you to refuse. A question is put \
        when something an agent is about to do needs the person's yes first: a tool call that \
        is reviewed, a folder or a site outside what it may reach, running without the sandbox, \
        or a change to what limits an agent. The question stays open until the person answers \
        it; work that was waiting inside a turn may end meanwhile and is taken up again when \
        they do.\n\n\
        Only the person can allow a question, by answering it themselves: with its buttons, or \
        by saying or typing \"allow\" in the conversation that asked or in a chat linked to \
        Swage. An allowing answer from you is refused. So where the person asks what is waiting \
        on them, tell them what each question asks, from its `prompt`, and where it was asked.",
    operations: &["list_pending_questions", "answer_pending_question"],
    admits: &[],
    limits: |_, _| false,
};

#[cfg(test)]
mod tests;
