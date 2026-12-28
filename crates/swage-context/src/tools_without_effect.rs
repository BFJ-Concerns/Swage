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
//! to say. A setting is called what the Settings page calls it, and a rule in
//! a configuration file what the file calls it, so that the person an agent
//! tells can find it.
//!
//! A line speaks of one rule, and says nothing of what the other rules do: a
//! name that takes changes to several rules stands on a line for each, and a
//! note after the lines says which names those are. Every line has to read
//! true of each kind of name a definition can list: a tool, a bundle, which
//! stands for the tools it holds, and `*`.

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
             by naming it in those rules, or a bundle that holds it; a `*` there leaves some \
             tools out.",
            setting("allow")
        ),
        ToolWithoutEffectReason::Denied => format!(
            "withheld by the installation's {}, under {TOOL_SETTINGS}. A rule there withholds \
             every tool whose name it matches, so the rule to change may be a pattern and \
             not a name.",
            setting("deny")
        ),
        // The file's allow list stands in place of the installation's, so
        // this line says nothing of what the installation grants: where the
        // installation's rules have to change as well, the name is on their
        // line too.
        ToolWithoutEffectReason::WithheldByFile => "withheld by the tool rules in the \
             `config.toml` of the topic or of the agent, under `[tools]`, which is where \
             this is changed whatever the installation's rules grant. An `allow` list in \
             that file stands in place of the installation's and grants only what it names, \
             with a `*` leaving some tools out; a `deny` list in that file withholds every \
             tool a rule in it matches."
            .to_owned(),
        ToolWithoutEffectReason::InstallationBundle => format!(
            "the name of one of the installation's {}, under {TOOL_SETTINGS}. An agent \
             definition's allow list reads only the bundles the definition sets out itself, so \
             the definition, under {AGENT_SETTINGS}, has to name the tools it wants from that \
             bundle one by one.",
            setting("bundles")
        ),
    }
}

/// Where a reason's line stands among the lines. A bundle's line comes first,
/// since it says what the name is before another line says what withholds
/// the bundle's tools; then a grant before a denial, as the data lists the
/// rules against a name.
fn reading_order(reason: ToolWithoutEffectReason) -> u8 {
    match reason {
        ToolWithoutEffectReason::InstallationBundle => 0,
        ToolWithoutEffectReason::NotAllowed => 1,
        ToolWithoutEffectReason::WithheldByFile => 2,
        ToolWithoutEffectReason::Denied => 3,
    }
}

/// What is said after the lines of the names that a line alone leaves open
/// to misreading: `*`, which is no tool, and each name on more than one
/// line, which a reader could take to need one of its changes. Empty where
/// the lines hold neither.
fn reading_notes(tools: &[ToolWithoutEffect]) -> String {
    let mut notes = Vec::new();
    if tools.iter().any(|tool| tool.name == "*") {
        notes.push(
            "`*` is listed because the definition's `*` gives none of the tools it stands \
             for: each line that lists it names a change needed before it gives any."
                .to_owned(),
        );
    }
    let mut repeated: Vec<String> = Vec::new();
    for (at, tool) in tools.iter().enumerate() {
        let name = format!("`{}`", tool.name);
        if !repeated.contains(&name) && tools[at + 1..].iter().any(|later| later.name == tool.name)
        {
            repeated.push(name);
        }
    }
    match repeated.as_slice() {
        [] => {}
        [name] => notes.push(format!(
            "{name} is on more than one line and needs the change on each of them: one of \
             those changes made alone leaves it as it is."
        )),
        [names @ .., last] => notes.push(format!(
            "{} and {last} are each on more than one line, and each needs the change on \
             every line that lists it: one of those changes made alone leaves it as it is.",
            names.join(", ")
        )),
    }
    notes.join(" ")
}

/// One line for each reason among `tools`: the names that share it, then why
/// and where. A name is on a line for every rule that has to change before
/// it gives the agent anything, and where the lines hold `*` or such a name,
/// a paragraph after them says how those are read. Empty for an empty list;
/// the caller decides whether anything is said at all.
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
    by_reason.sort_by_key(|(reason, _)| reading_order(*reason));
    let lines = by_reason
        .into_iter()
        .map(|(reason, names)| format!("- {}: {}", names.join(", "), why_and_where(reason)))
        .collect::<Vec<_>>()
        .join("\n");
    let notes = reading_notes(tools);
    if notes.is_empty() {
        lines
    } else {
        format!("{lines}\n\n{notes}")
    }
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

    /// Names that share a reason share a line, so the reason is read once.
    /// Each line names its setting as the Settings page labels it, and a
    /// bundle's line stands first.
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
            lines[0]
                .starts_with("- `scheduling`: the name of one of the installation's Tool bundles"),
            "{text}"
        );
        assert!(
            lines[1].starts_with(
                "- `channel`, `settings`: not granted by the installation's Tool allow rules, \
                 under Settings → Tools."
            ),
            "{text}"
        );
        assert!(
            lines[2].starts_with(
                "- `url_fetch`: withheld by the tool rules in the `config.toml` of the topic \
                 or of the agent, under `[tools]`"
            ),
            "{text}"
        );
        assert!(
            lines[3].starts_with("- `shell`: withheld by the installation's Tool deny rules"),
            "{text}"
        );
    }

    /// A name under several rules is on the line of each, and the paragraph
    /// after the lines names it, so that no reader takes one change for all
    /// of them. `*` is explained there wherever it is listed.
    #[test]
    fn a_name_on_several_lines_and_a_wildcard_are_explained_after_the_lines() {
        use ToolWithoutEffectReason::{Denied, InstallationBundle, NotAllowed, WithheldByFile};

        let text = lines(&[
            named("settings", NotAllowed),
            named("settings", Denied),
            named("shell", Denied),
        ]);
        let (lines_alone, notes) = text.split_once("\n\n").expect(&text);
        let listed: Vec<&str> = lines_alone.lines().collect();
        assert!(listed[0].starts_with("- `settings`: not granted"), "{text}");
        assert!(
            listed[1].starts_with("- `settings`, `shell`: withheld"),
            "{text}"
        );
        assert!(
            notes.starts_with("`settings` is on more than one line and needs the change on each"),
            "{text}"
        );

        let text = lines(&[
            named("*", WithheldByFile),
            named("*", Denied),
            named("configuration", InstallationBundle),
            named("configuration", NotAllowed),
            named("channel", NotAllowed),
        ]);
        let (lines_alone, notes) = text.split_once("\n\n").expect(&text);
        let listed: Vec<&str> = lines_alone.lines().collect();
        assert!(
            listed[0].starts_with("- `configuration`: the name"),
            "{text}"
        );
        assert!(
            listed[1].starts_with("- `configuration`, `channel`: not granted"),
            "{text}"
        );
        assert!(notes.starts_with("`*` is listed because"), "{text}");
        assert!(
            notes.contains("`*` and `configuration` are each on more than one line"),
            "{text}"
        );

        assert!(!lines(&[named("*", Denied)]).contains("more than one line"));
        assert!(!lines(&[named("shell", Denied)]).contains("\n\n"));
    }
}
