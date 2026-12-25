//! The questions sessions are waiting on the person to answer, as Activity
//! lists them under *Waiting on you* and answers them. An agent answering
//! one stands in for the person ([`crate::stand_in`]).

use swage_tool::configuration;

use super::ResourceRoutes;

pub(super) const PENDING_QUESTION: ResourceRoutes = ResourceRoutes {
    resource: configuration::PENDING_QUESTION,
    about: "Read the questions that conversations in this installation are waiting on the \
        person to answer, and answer one in the person's place. A conversation asks a question \
        when something it is about to do needs the person's say first: a tool call that is \
        reviewed, a folder or a site outside what it may reach, running without the sandbox, \
        or a switch to unrestricted permissions. The turn that asked waits until the question \
        is answered or its time runs out.\n\n\
        It applies when the person asks what is waiting on them, or has asked you to decide \
        waiting questions for them. Your answer is taken as theirs. An allowing answer lets \
        the waiting call run with that conversation's permissions, not yours, and neither you \
        nor the person sees it again before it runs. So read a question's `prompt`, \
        `tool_name` and `tool_arguments` before answering it, and allow only what the person \
        has told you they want allowed. Refuse only what they have told you to refuse. A \
        question their instructions do not cover is left waiting: tell them it is there. \
        A switch to unrestricted permissions is always the person's to allow, and an allowing \
        answer to one is refused. \
        Which calls are asked about at all is `security_settings`'s to change, and a \
        question a workflow run is waiting on is `workflow_question`'s to answer.\n\n\
        An allowing answer carries one of the scopes the question lists under `offered`. \
        `once` allows this one question. `session` is remembered by the conversation that \
        asked, which stops asking about the same thing. `topic` is remembered for every \
        conversation in that topic, and `everywhere` for every conversation. Not every \
        question offers every scope: a site's offers no `once`, running without the sandbox \
        only `session`. `offered` lists them narrowest first, so give the first unless the \
        person asked for the answer to be remembered, and always name it: an allowing answer \
        without `scope` is taken as `once`, which a question that does not offer it refuses. \
        A refusal takes no scope; `reason` is kept with either answer.\n\n\
        A question raised by your own work cannot be answered from here: one from this \
        conversation, from a conversation that started it, or from one it started or \
        opened. An answer you have remembered never answers your own work's later questions, whatever \
        its scope: those are still asked, and are the person's. Every answer given here is \
        recorded as yours, not as the person's.",
    about_other_tools: &[],
    operations: &["list_pending_questions", "answer_pending_question"],
    admits: &["answer_pending_question"],
};

#[cfg(test)]
mod tests;
