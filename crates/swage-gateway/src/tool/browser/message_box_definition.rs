//! What a model is shown when a website opens a message box in this session's
//! browser: the introduction placed above the box in a snapshot, the fallback
//! wording and button names for a leaving question, notices after an answer
//! in a separate window, and errors when a call cannot proceed.

/// Placed above a message box the website opened, in the snapshot returned in
/// place of the page. The same text introduces every kind of box; code renders
/// the box itself underneath, with its message quoted.
pub(crate) const SHOWN: &str = "The website opened a message box. The page waits until it is answered, and nothing else \
     on it can be read or used meanwhile. Answer it with `browser_act` using the refs below \
     — an answer acts on the site as a button on the page does.";

/// Stands as the message of a leaving question, since browsers do not pass on
/// the website's own words for it. Code quotes this string.
pub(crate) const LEAVING: &str =
    "This page asks whether to leave it; what was entered on it may be lost.";

/// Button name for choosing to leave on a leaving question.
pub(crate) const LEAVE: &str = "Leave";

/// Button name for choosing to stay on a leaving question.
pub(crate) const STAY: &str = "Stay";

pub(crate) const MAIN_PAGE: &str = "This snapshot shows the main page. ";

pub(crate) const WINDOW_CLOSED: &str = "The separate window where you answered the message \
     box has closed.";

pub(crate) const WHEN_CLOSED: &str =
    "That alone does not tell you what the website did with your answer.";

pub(crate) const WINDOW_STILL_OPEN: &str = "The separate window where you answered the message \
     box is still open, but you cannot see inside it.";

pub(crate) const WHEN_OPEN: &str =
    "The window being open does not tell you what the website did with your answer.";

/// Prefix an observation error after answering a box in a separate window.
pub(crate) const ERROR_WINDOW_CLOSED: &str =
    "Box answered. Separate window closed. Site response unknown.";

pub(crate) const ERROR_WINDOW_STILL_OPEN: &str =
    "Box answered. Separate window open. Site response unknown.";

/// Follow with the reason the site was refused or could not be identified.
/// Where that reason is the person's no to the site, the model is then told
/// not to try for the site again, so this says what handing over is for: the
/// box, which the person answers. It stays short because the whole is cut at
/// a set length and the reason's own way out stands after it.
pub(crate) const CANNOT_ANSWER: &str =
    "A message box blocks the page, and only the person may answer it: use `browser_hand_over`.";

/// Tool error when another browser call arrives while a website's message box
/// is open. Kept on one short line so the whole message reaches the model after
/// the tool's name.
pub(crate) const ANSWER_FIRST: &str = "The website has a message box open on this page, so this call did nothing. Answer it with \
     `browser_act` before doing anything else on the page; call `browser_snapshot` if you need \
     to see it and its refs.";

/// Tool error when a website's message box had already closed by itself before
/// the model's answer reached it. Kept on one short line, as above.
pub(crate) const ALREADY_CLOSED: &str = "The website's message box had already closed before your answer reached it, so the answer \
     had no effect. Call `browser_snapshot` to read the page as it now stands.";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everything_a_model_is_told_is_said() {
        for text in [SHOWN, LEAVING, LEAVE, STAY, ANSWER_FIRST, ALREADY_CLOSED] {
            assert!(!text.trim().is_empty());
        }
    }

    #[test]
    fn tool_errors_stay_on_one_short_line() {
        for text in [ANSWER_FIRST, ALREADY_CLOSED] {
            assert!(!text.contains('\n'));
            assert!(text.chars().count() <= 320);
        }
    }
}
