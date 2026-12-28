//! Notices and errors shared by the browser tools.

/// Follow with the masked host and the reason the address was refused.
pub(crate) const PRIVATE_ADDRESS: &str = "Approving the site cannot grant access to this private address. The operator can add \
     the host to `allow_hosts` under `[tools.browser]` in `config.toml` and restart the gateway.";

/// For a page that can no longer be pictured, even after a change of document.
pub(crate) const SCREENSHOTS_WITHHELD: &str = "To protect private input, Swage withholds screenshots until this page closes, even if \
     you click, scroll or navigate elsewhere on it. Continue from the text snapshot where \
     possible. A newly opened page can be pictured if screenshots are enabled and the usual \
     privacy checks pass.";

pub(crate) const PAGE_UNRESPONSIVE: &str = "The page did not respond in time. An action may have taken effect. Do not repeat it \
     while the outcome is unclear. If the page stays stuck, ask the person to choose “Open its \
     browser” in Session actions, then “Close without finishing”. You can then reopen the site \
     with `browser_navigate`.";
