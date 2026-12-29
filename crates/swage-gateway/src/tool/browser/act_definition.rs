//! What a model is shown of the browser tool that acts on a page: its name,
//! its description and its parameter schema, with the arguments each action
//! never reads.
//!
//! One `action` argument names what to do, and every other argument means
//! one thing whichever action reads it. `ref` is always the element acted
//! on. What an action needs beyond it has an argument of its own (`text`
//! for typing, `option` for a selection, `direction` for a scroll), so an
//! action added here brings its own argument and never borrows one whose
//! description would then have to say "or". `text` alone may hold a
//! stored login's reference, so nothing but text to enter goes in it.
//!
//! [`parameters`] describes the canonical call: each `oneOf` branch names
//! the arguments its action takes, and [`IGNORED`] names the rest for that
//! action, so the two change together.

use serde_json::{Value, json};
use swage_tool::normalisation::IgnoredArguments;

pub(super) const NAME: &str = "browser_act";

pub(super) const DESCRIPTION: &str = "Act on the page this session's browser is on, and \
     return a snapshot of the page as the action left it. A click, typed text and a \
     selection act on the site as the signed-in person would: they can submit, send, buy \
     or delete, and nothing here undoes them.\n\n\
     The result is what `browser_navigate` returns, with new refs. Its `url` and `title` \
     show where an action that opened another page has led. After a click, a selection or \
     a scroll it can also carry a screenshot under `images`, naming the file it is saved \
     in.\n\n\
     If the website opens a message box, the result is a snapshot of the box in place of \
     the page, with an empty `title`, and other browser calls but `browser_snapshot` and \
     `browser_hand_over` are refused until you answer it here: click one of its buttons, \
     or type into its textbox with `submit` true. Answering acts on the site as a button \
     on the page does, so OK can delete, send or leave a half-filled form. It returns the \
     page as it then stands, or the next box.\n\n\
     `browser_navigate` opens an address, and has to have opened one first. \
     `browser_snapshot` reads the page again without acting on it.";

pub(super) const IGNORED: &[IgnoredArguments] = &[
    IgnoredArguments {
        action: "click",
        arguments: &["text", "replace", "submit", "option", "direction"],
    },
    IgnoredArguments {
        action: "type",
        arguments: &["option", "direction"],
    },
    IgnoredArguments {
        action: "select",
        arguments: &["text", "replace", "submit", "direction"],
    },
    IgnoredArguments {
        action: "scroll",
        arguments: &["text", "replace", "submit", "option"],
    },
];

pub(super) fn parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "action": {
                "type": "string",
                "enum": ["click", "type", "select", "scroll"],
                "description": "`click` clicks the element `ref`. `type` enters `text` in the \
                    field `ref`. `select` chooses `option` in the dropdown or list box `ref`. \
                    `scroll` moves the view, by `direction` or to the element `ref`, which also \
                    brings in what a page loads as it is scrolled."
            },
            "ref": {
                "type": "string",
                "description": "The element to act on, by its ref in the most recent snapshot. Every `browser_*` call returns new refs, and an earlier one is refused."
            },
            "text": {
                "type": "string",
                "description": "For `type`: the text to enter. A stored login's reference \
                    (`secret://...`) in place of it enters the password, token or code it stands \
                    for, which is kept out of the conversation, the record and later snapshots."
            },
            "replace": {
                "type": "boolean",
                "description": "For `type`: false adds the text to the end of what the field holds. Left out or true, the text takes its place."
            },
            "submit": {
                "type": "boolean",
                "description": "For `type`: true then submits the field's form, as pressing Enter in it would, or accepts a message box, as clicking OK would."
            },
            "option": {
                "type": "string",
                "description": "For `select`: the option's label as the snapshot shows it, or its underlying value, matched exactly."
            },
            "direction": {
                "type": "string",
                "enum": ["up", "down"],
                "description": "For `scroll` without `ref`: which way to move, by most of a screen."
            }
        },
        "required": ["action"],
        "additionalProperties": false,
        "oneOf": [
            {
                "properties": { "action": { "const": "click" } },
                "required": ["ref"],
                "propertyNames": { "enum": ["action", "ref"] }
            },
            {
                "properties": { "action": { "const": "type" } },
                "required": ["ref", "text"],
                "propertyNames": { "enum": ["action", "ref", "text", "replace", "submit"] }
            },
            {
                "properties": { "action": { "const": "select" } },
                "required": ["ref", "option"],
                "propertyNames": { "enum": ["action", "ref", "option"] }
            },
            {
                "properties": { "action": { "const": "scroll" } },
                "anyOf": [{ "required": ["direction"] }, { "required": ["ref"] }],
                "propertyNames": { "enum": ["action", "ref", "direction"] }
            }
        ]
    })
}
