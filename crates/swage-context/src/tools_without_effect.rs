//! What a model is told about the tools an agent definition names without
//! giving them: for each, why an agent run under the definition is without
//! it, and where that is changed.
//!
//! The lines are instruction text, stated here once for every place a model
//! reads them, so edits to them are drafting-tier work. Each place frames
//! them for its own reader: the orientation tells the agent that lacks the
//! tools, and a tool that saves or lists definitions tells the agent that
//! named them. The lines themselves address nobody, so that any frame can
//! hold them, and say nothing of who makes the change, which is the frame's
//! to say. A setting is called what the Settings page calls it, so that the
//! person an agent tells can find it.

use swage_protocol::client::context::{ToolWithoutEffect, ToolWithoutEffectReason};
use swage_protocol::client::settings_labels::SETTINGS_DOCUMENT;

/// The Settings page that holds the installation's tool rules, and the one
/// that holds the agent definitions.
const TOOL_SETTINGS: &str = "Settings → Tools";
const AGENT_SETTINGS: &str = "Settings → Agents";

/// What a line says after the names: why they give the agent nothing and
/// where that is changed. It reads after one name or several.
fn why_and_where(reason: ToolWithoutEffectReason) -> String {
    let setting = |field: &str| SETTINGS_DOCUMENT.label(&["tools", field]);
    match reason {
        ToolWithoutEffectReason::NotAllowed => format!(
            "not granted by the installation's {}, under {TOOL_SETTINGS}. A tool is granted \
             by naming it in those rules; a `*` there leaves some tools out.",
            setting("allow")
        ),
        ToolWithoutEffectReason::Denied => format!(
            "withheld by the installation's {}, under {TOOL_SETTINGS}, for as long as a rule \
             there matches the name.",
            setting("deny")
        ),
        ToolWithoutEffectReason::WithheldByFile => format!(
            "granted by the installation's rules under {TOOL_SETTINGS}, and withheld by the \
             `config.toml` of the topic or of the agent, which is where that is changed."
        ),
        ToolWithoutEffectReason::InstallationBundle => format!(
            "the name of one of the installation's {}, under {TOOL_SETTINGS}. An agent \
             definition reads only the bundles it defines itself, so the definition, under \
             {AGENT_SETTINGS}, has to name the tools it wants from that bundle one by one.",
            setting("bundles")
        ),
    }
}

/// One line for each reason among `tools`, in the order the reasons first
/// appear: the names that share it, then why and where. Empty for an empty
/// list; the caller decides whether anything is said at all.
pub fn lines(tools: &[ToolWithoutEffect]) -> String {
    let mut by_reason: Vec<(ToolWithoutEffectReason, Vec<String>)> = Vec::new();
    for tool in tools {
        let name = format!("`{}`", tool.name);
        match by_reason
            .iter_mut()
            .find(|(reason, _)| *reason == tool.reason)
        {
            Some((_, names)) => names.push(name),
            None => by_reason.push((tool.reason, vec![name])),
        }
    }
    by_reason
        .into_iter()
        .map(|(reason, names)| format!("- {}: {}", names.join(", "), why_and_where(reason)))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(name: &str, reason: ToolWithoutEffectReason) -> ToolWithoutEffect {
        ToolWithoutEffect {
            name: name.into(),
            reason,
        }
    }

    /// Names that share a reason share a line, so the reason is read once,
    /// and each line names its setting as the Settings page labels it.
    #[test]
    fn names_sharing_a_reason_share_a_line_that_names_the_setting() {
        use ToolWithoutEffectReason::{Denied, InstallationBundle, NotAllowed, WithheldByFile};

        assert_eq!(lines(&[]), "");

        let text = lines(&[
            named("channel", NotAllowed),
            named("scheduling", InstallationBundle),
            named("settings", NotAllowed),
            named("shell", Denied),
            named("url_fetch", WithheldByFile),
        ]);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 4, "{text}");
        assert!(
            lines[0].starts_with(
                "- `channel`, `settings`: not granted by the installation's Tool allow rules, \
                 under Settings → Tools."
            ),
            "{text}"
        );
        assert!(
            lines[1]
                .starts_with("- `scheduling`: the name of one of the installation's Tool bundles"),
            "{text}"
        );
        assert!(
            lines[2].starts_with("- `shell`: withheld by the installation's Tool deny rules"),
            "{text}"
        );
        assert!(
            lines[3].starts_with("- `url_fetch`: granted by the installation's rules"),
            "{text}"
        );
    }
}
