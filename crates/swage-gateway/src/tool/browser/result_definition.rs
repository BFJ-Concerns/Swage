//! Notices and errors shared by the browser tools.

/// Follow with the masked host and the reason the address was refused.
pub(crate) const PRIVATE_ADDRESS: &str = "Site approval cannot grant private access. The person can allow the host in \
     Settings → Security, or an authorised agent can save it in `browser_hosts` with \
     `security_settings`. Changes apply from the next message.";

/// For a page that can no longer be pictured, even after a change of document.
pub(crate) const SCREENSHOTS_WITHHELD: &str = "To protect private input, Swage withholds screenshots until this page closes, even if \
     you click, scroll or navigate elsewhere on it. Continue from the text snapshot where \
     possible. A newly opened page can be pictured if screenshots are enabled and the usual \
     privacy checks pass.";

pub(crate) const PAGE_UNRESPONSIVE: &str = "The page timed out. An action may have taken effect. Do not repeat it while the \
     outcome is unclear. If the page stays stuck, ask the person to choose Session actions \
     → Open its browser → Close without finishing. Then reopen the site with `browser_navigate`";
