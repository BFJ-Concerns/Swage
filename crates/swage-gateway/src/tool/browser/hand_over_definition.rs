//! What a model is shown of the tool that asks the person to use the page
//! themselves: its name, its description and its parameter schema, with what
//! it answers where the person has not done so, and what any browser call
//! answers while they have the page.

use serde_json::{Value, json};

pub(crate) const NAME: &str = "browser_hand_over";

pub(super) const DESCRIPTION: &str = "";

/// What `reason` is for. The person reads it in the question they are asked,
/// under the site's address.
const REASON: &str = "";

/// The session's browser has no page of a website open to hand over.
pub(crate) const NO_PAGE: &str = "";

/// The page's address holds a stored secret, so the question cannot say
/// where the person would be going.
pub(crate) const SECRET_ADDRESS: &str = "";

/// The turn runs with nobody there to ask.
pub(super) const NOBODY_THERE: &str = "";

/// The person chose not to, or closed the page without finishing.
pub(super) const NOT_DONE: &str = "";

/// The question's time ran out.
pub(super) const UNANSWERED: &str = "";

/// Any browser call, this tool's included, while the person has the page:
/// because an agent asked, or because they took it unasked.
pub(crate) const PAGE_WITH_PERSON: &str = "";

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
