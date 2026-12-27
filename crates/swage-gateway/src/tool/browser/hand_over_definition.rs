//! What a model is shown of the tool that asks the person to use the page
//! themselves: its name, its description and its parameter schema, with what
//! it answers where the person has not done so, and what any browser call
//! answers while they have the page.

use serde_json::{Value, json};

pub(crate) const NAME: &str = "browser_hand_over";

pub(super) const DESCRIPTION: &str = "Ask the person to take a step themselves on the page this session's browser is on, wait \
     until they hand the page back, and return a snapshot of it as they left it. It is for a \
     step that only a person can take, such as a sign-in you have no registered secret for, a \
     code sent to their phone, or a check that a person is there. `browser_act` takes every \
     other step, typing a registered secret included.\n\n\
     The person is asked in the conversation and shown the page as it stands, so bring the \
     page to that step first. What they type goes to the website. What they typed in a \
     password field, or in one the website marks for a code, is masked in what you read, and \
     the rest of the page is as it stands, so a password or a code that the page itself still \
     shows may be in it. Use this in place of asking them to send one in the conversation. \
     This browser cannot use a passkey kept on their own phone or computer: a \
     website that asks for one has to be signed in to another way, such as with a code. A \
     website they sign in to stays signed in for later sessions.\n\n\
     The result is what `browser_navigate` returns: the snapshot, with new refs that replace \
     all earlier ones, and the page's `url` and `title`, which show where the person ended. \
     The call fails, with the step not taken, when `browser_navigate` has opened no website in \
     this session, when nobody is there to ask, and when the person declines or does not \
     answer.";

/// What `reason` is for. The person reads it in the question they are asked,
/// under the site's address.
const REASON: &str = "What the person is to do on the page and why you need it, said to them in a sentence or \
     two. They read it straight after \"The agent asks you to do something yourself in its \
     browser, on\", the website's address and a colon, so begin with what to do.";

/// Told to the person under `reason`, wherever the question reaches them.
pub(super) const BEFORE_HANDING_BACK: &str = "What you type in a password field, or in one the website marks for a code, is masked from \
     the agent. It reads the rest of the page as it stands when you hand it back, so finish the \
     step first: it may read a password or a code that the page itself still shows.";

/// The session's browser has no page of a website open to hand over.
pub(crate) const NO_PAGE: &str = "This session's browser has no website open, so there was no page to show the person and \
     they were not asked. Open the website with `browser_navigate`, go to the step that needs \
     them, then call this again.";

/// The website's own address holds a stored secret, so the question cannot say
/// where the person would be going.
pub(crate) const SECRET_ADDRESS: &str = "The website's address contains a stored secret, so the person could not be shown where \
     they would be going, and they were not asked. If the website can be reached at an address \
     without the secret, open that with `browser_navigate` and call this again. Otherwise \
     carry on without the step and tell the person what is left undone, without repeating the \
     address.";

/// The turn runs with nobody there to ask.
pub(super) const NOBODY_THERE: &str = "Nobody is there to ask while this work runs, so the person was not asked. Do what you \
     can without the step, and say in your result what needs the person and on which website. \
     If it is a sign-in, they can do it in Settings, under Security, and the website will \
     then be signed in the next time this work runs.";

/// The person chose not to, or closed the page without finishing.
pub(super) const NOT_DONE: &str = "The person was asked and the step was not taken: they chose not to, or closed the page \
     without finishing. If they had opened the page, it is now closed and `browser_navigate` \
     opens the website again; otherwise it is as you left it. Do not ask again straight away. \
     Carry on without the step, or say what is left undone without it.";

/// The question's time ran out, or the person opened the page and left it.
pub(super) const UNANSWERED: &str = "The person was asked, and the time for an answer ran out before they said the step was \
     done. If they had opened the page, it is now closed and `browser_navigate` opens the \
     website again; otherwise it is as you left it. Carry on without the step, or say what is \
     left undone without it.";

/// Any browser call, this tool's included, while the person has the page:
/// because an agent asked, or because they took it unasked.
pub(crate) const PAGE_WITH_PERSON: &str = "The person is using this session's browser page themselves, so this call did nothing. \
     Nothing is wrong with the page, and every browser call is turned away until they hand it \
     back, which can take many minutes. Do other work meanwhile. Once nothing is left that \
     can be done without the page, end your turn, saying that you are waiting for them to \
     finish with it.";

pub(super) fn parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "reason": {"type": "string", "description": REASON},
        },
        "required": ["reason"],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everything_a_model_is_told_is_said() {
        for text in [
            DESCRIPTION,
            REASON,
            BEFORE_HANDING_BACK,
            NO_PAGE,
            SECRET_ADDRESS,
            NOBODY_THERE,
            NOT_DONE,
            UNANSWERED,
            PAGE_WITH_PERSON,
        ] {
            assert!(!text.trim().is_empty());
        }
    }
}
