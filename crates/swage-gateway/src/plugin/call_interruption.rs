//! What the caller of a plugin's tool or reply control reads when the call
//! was cut short instead of ending in its handler's result.
//!
//! The model reads a tool call's failure and the person reads a reply
//! control's. Both call paths take their words from here, so one cause reads
//! the same through either. Each wording names the cause, then says what
//! holds for the plugin afterwards: its reader decides from that whether
//! calling again can help. A wording is lower case and unpunctuated at its
//! end, because a call path may set it inside a longer message.

use swage_plugin::Termination;

/// The plugin's isolate was terminated under the call, at a limit or by a
/// stop. A retired isolate serves no more calls.
pub(super) fn terminated(termination: Termination) -> String {
    match termination {
        Termination::Retired => REMOVED.to_owned(),
        _ => format!("{termination}; the plugin starts afresh on its next call"),
    }
}

/// The plugin was removed while the call was running, and its isolate was
/// retired under it. Nothing of the plugin's serves afterwards, so the
/// wording promises no later call.
pub(super) const REMOVED: &str = "the plugin was removed while this was running, so it was stopped \
     before it finished; the plugin is no longer installed";
