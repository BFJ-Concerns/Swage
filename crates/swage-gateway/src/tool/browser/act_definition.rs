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

pub(super) const DESCRIPTION: &str = "Act on the page this session's browser is on, and return a snapshot of the page as the \
     action left it. `action` names one of four things to do: `click` an element, `type` \
     text into a field, `select` an option in a dropdown or list box, or `scroll` the page. \
     The element is named by its `ref`, taken from the most recent snapshot.\n\n\
     A click, typed text and a selection act on the site as the signed-in operator would: \
     they can submit, send, buy or delete, and nothing here undoes them. A scroll only \
     moves the view, which matters on a page that loads more of its content as it is \
     scrolled.\n\n\
     The result is what `browser_navigate` returns: the snapshot, with new refs, and the \
     page's `url` and `title`, which show where an action that opened another page has \
     led. After a click, a selection or a scroll it can also carry a screenshot of the \
     page under `images`, naming the file it is saved in.\n\n\
     If the website opens a message box, the result is a snapshot of the box in place of \
     the page, with an empty `title` and no screenshot, and other browser calls apart \
     from `browser_snapshot` and `browser_hand_over` are refused until it is answered. Answer it here by clicking \
     a button's `ref`, or when it has a textbox, typing into it and clicking OK (or \
     setting `submit` to `true` to do both). Answering acts on the site as a button on \
     the page does — OK can delete, send or leave a half-filled form — and returns the \
     page as it then stands, or the next box if the website opened another.\n\n\
     The call fails until `browser_navigate` has opened a page in this session. \
     `browser_navigate` is also how to go to an address, and `browser_snapshot` reads the \
     page again without acting on it.";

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
                "description": "What to do on the page. `click` clicks the element `ref` names. `type` enters `text` in the field `ref` names, as `replace` and `submit` say. `select` chooses `option` in the dropdown or list box `ref` names. `scroll` moves the page most of a screen in `direction`, or brings the element `ref` names into view. An action reads only the arguments named for it here, so leave the others out."
            },
            "ref": {
                "type": "string",
                "description": "The element to act on — or a button or textbox in an open message box — named by its ref from the most recent snapshot. Every `browser_*` call returns a new snapshot with new refs, and a ref from an earlier one is refused, since the element it named may no longer be there. `click`, `type` and `select` need it. For `scroll` it names an element to bring into view; leave it out to scroll by `direction`."
            },
            "text": {
                "type": "string",
                "description": "For `type`, the text to enter, in a page field or a message box's textbox. It may be a stored login's reference (`secret://...`) in place of a value: the password, token or code it stands for is then what is entered, and it is kept out of the conversation, the record and the snapshots that follow."
            },
            "replace": {
                "type": "boolean",
                "description": "For `type`. Left out or `true`, the text becomes the field's whole value. `false` keeps what the field already holds and adds the text to the end of it."
            },
            "submit": {
                "type": "boolean",
                "description": "For `type`. `true` submits the form the field belongs to once the text is entered, as pressing Enter in the field would, or in a message box accepts it as clicking OK would. Left out or `false`, nothing is submitted and a message box stays open until you click a button."
            },
            "option": {
                "type": "string",
                "description": "For `select`, the option to choose: its label as the snapshot shows it, or its underlying value. It is matched exactly, and one that matches neither fails the call saying so."
            },
            "direction": {
                "type": "string",
                "enum": ["up", "down"],
                "description": "For `scroll`, which way to move the page, by most of a screen. Leave it out to bring the element `ref` names into view: given both, the ref decides."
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
