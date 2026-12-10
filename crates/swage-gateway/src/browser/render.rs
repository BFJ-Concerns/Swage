use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use chromiumoxide::cdp::browser_protocol::accessibility::{
    AxNode, AxNodeId, AxProperty, AxPropertyName, AxValue,
};
use chromiumoxide::cdp::browser_protocol::dom::BackendNodeId;

use swage_core::secret_masking::mask_record_text;

use super::mask_browser_text;

pub type RefTable = HashMap<String, RefEntry>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefEntry {
    pub reference: String,
    pub backend_node_id: BackendNodeId,
    pub selector: Option<String>,
    pub role: String,
    pub name: String,
}

#[derive(Debug, Clone)]
pub struct RenderedSnapshot {
    pub output: String,
    pub full_output: Option<String>,
    pub refs: RefTable,
}

#[derive(Debug, Clone)]
struct RenderLine {
    text: String,
    depth: usize,
    meta: Option<RenderLineMeta>,
}

#[derive(Debug, Clone)]
struct RenderLineMeta {
    subtree_end: usize,
    subtree_nodes: usize,
    subtree_weight: usize,
    has_interactive: bool,
    has_opening: bool,
    has_page_outline: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum SnapshotPriority {
    #[default]
    PageOutline,
    Interactive,
}

pub fn render_snapshot(
    nodes: &[AxNode],
    url: &str,
    title: &str,
    snapshot_seq: u64,
    max_bytes: usize,
    masked_backend_nodes: &HashSet<BackendNodeId>,
) -> RenderedSnapshot {
    prepare_snapshot(nodes, url, title, snapshot_seq, masked_backend_nodes, &[])
        .finish(max_bytes, SnapshotPriority::default())
}

pub(super) struct PreparedSnapshot {
    lines: Vec<RenderLine>,
    refs: RefTable,
    has_page_content: bool,
    full_output: String,
}

impl PreparedSnapshot {
    pub(super) fn has_page_content(&self) -> bool {
        self.has_page_content
    }

    pub(super) fn exceeds(&self, max_bytes: usize) -> bool {
        self.full_output.len() > max_bytes
    }

    pub(super) fn finish(self, max_bytes: usize, priority: SnapshotPriority) -> RenderedSnapshot {
        let (output, full_output) = if self.exceeds(max_bytes) {
            (
                truncate_snapshot(&self.lines, self.full_output.len(), max_bytes, priority),
                Some(self.full_output),
            )
        } else {
            (self.full_output, None)
        };
        RenderedSnapshot {
            output,
            full_output,
            refs: self.refs,
        }
    }
}

pub(super) fn prepare_snapshot(
    nodes: &[AxNode],
    url: &str,
    title: &str,
    snapshot_seq: u64,
    masked_backend_nodes: &HashSet<BackendNodeId>,
    secrets: &[String],
) -> PreparedSnapshot {
    let header = snapshot_header(url, title, snapshot_seq);
    let mut renderer = Renderer::new(header, snapshot_seq, masked_backend_nodes, secrets);
    let tree = AxTree::new(nodes);
    for node in nodes.iter().filter(|node| node.parent_id.is_none()) {
        renderer.render_node(&tree, node, 0, false, false, false);
    }
    // A partial AX tree can omit the parent of a returned node.
    if !renderer.has_page_content {
        for node in nodes.iter().filter(|node| {
            node.parent_id
                .as_ref()
                .is_some_and(|id| !tree.by_id.contains_key(id))
        }) {
            renderer.render_node(&tree, node, 0, false, false, false);
        }
    }
    let full_output = join_render_lines(&renderer.lines);
    PreparedSnapshot {
        lines: renderer.lines,
        refs: renderer.refs,
        has_page_content: renderer.has_page_content,
        full_output,
    }
}

struct Renderer<'a> {
    secrets: &'a [String],
    refs: RefTable,
    next_ref: usize,
    snapshot_seq: u64,
    masked_backend_nodes: HashSet<BackendNodeId>,
    lines: Vec<RenderLine>,
    opening_started: bool,
    has_page_content: bool,
}

impl<'a> Renderer<'a> {
    fn new(
        lines: Vec<RenderLine>,
        snapshot_seq: u64,
        masked_backend_nodes: &HashSet<BackendNodeId>,
        secrets: &'a [String],
    ) -> Self {
        Self {
            secrets,
            refs: HashMap::new(),
            next_ref: 1,
            snapshot_seq,
            masked_backend_nodes: masked_backend_nodes.clone(),
            lines,
            opening_started: false,
            has_page_content: false,
        }
    }

    fn render_node(
        &mut self,
        tree: &AxTree<'_>,
        node: &AxNode,
        depth: usize,
        in_main: bool,
        in_opening: bool,
        in_navigation: bool,
    ) {
        if should_drop(node) {
            return;
        }
        // Ignored AX nodes can still own exposed descendants. Traverse these
        // wrappers without rendering them so content keeps its landmark ancestry.
        if node.ignored {
            if !self.is_masked(node) {
                for child in tree.children(node) {
                    self.render_node(tree, child, depth, in_main, in_opening, in_navigation);
                }
            }
            return;
        }
        let role = ax_value_string(node.role.as_ref()).unwrap_or_else(|| "node".to_string());
        // Supporting content can contain paragraphs before the article's lead,
        // such as an infobox table or navigation within the main landmark.
        let in_navigation = in_navigation || role == "navigation";
        let has_page_outline = in_navigation || role == "heading";
        let in_main = (in_main || matches!(role.as_str(), "main" | "article"))
            && !matches!(
                role.as_str(),
                "table"
                    | "grid"
                    | "treegrid"
                    | "navigation"
                    | "complementary"
                    | "contentinfo"
                    | "banner"
                    | "note"
            );
        // A paragraph holding only a space or a line break is spacing, not the
        // lead, so the opening's protection waits for one with text.
        let starts_opening = in_main
            && role == "paragraph"
            && !self.opening_started
            && self.has_unmasked_text(tree, node);
        self.opening_started |= starts_opening;
        let in_opening = in_opening || starts_opening;
        let mut name = ax_value_string(node.name.as_ref()).unwrap_or_default();
        let masked = self.is_masked(node);
        if role == "generic" && name.trim().is_empty() && !has_interesting_state(node) {
            if !masked {
                for child in tree.children(node) {
                    self.render_node(tree, child, depth, in_main, in_opening, in_navigation);
                }
            }
            return;
        }
        if role == "StaticText"
            && node
                .parent_id
                .as_ref()
                .and_then(|parent_id| tree.by_id.get(parent_id))
                .and_then(|parent| ax_value_string(parent.name.as_ref()))
                .is_some_and(|parent_name| parent_name == name.trim())
        {
            return;
        }

        mask_browser_text(&mut name, self.secrets);
        let name = name.trim();
        let mut display_role = role.clone();
        mask_browser_text(&mut display_role, self.secrets);
        let mut line = format!("{}- {}", "  ".repeat(depth), display_role);
        if !name.is_empty() {
            line.push_str(&format!(" \"{}\"", escape_text(name)));
        }
        let state_text = state_text(node, masked, self.secrets);
        if !state_text.is_empty() {
            line.push(' ');
            line.push_str(&state_text);
        }
        let actionable = is_actionable(node, &role);
        if role != "RootWebArea" {
            self.has_page_content |=
                (!masked && !name.is_empty()) || (actionable && node.backend_dom_node_id.is_some());
        }
        if actionable && let Some(backend_node_id) = node.backend_dom_node_id {
            // The reference token carries the snapshot that issued it, so the
            // action path can reject a ref from a superseded snapshot instead
            // of resolving whatever the same position means now.
            let reference = element_reference(self.snapshot_seq, self.next_ref);
            self.next_ref += 1;
            line.push_str(&format!(" ref={reference}"));
            self.refs.insert(
                reference.clone(),
                RefEntry {
                    reference,
                    backend_node_id,
                    selector: None,
                    role: display_role,
                    name: name.to_owned(),
                },
            );
        }
        let line_index = self.lines.len();
        mask_record_text(&mut line, self.secrets);
        self.lines.push(RenderLine {
            text: line,
            depth,
            meta: None,
        });
        if masked {
            self.finish_render_line(line_index, actionable, in_opening, has_page_outline);
            return;
        }
        for child in tree.children(node) {
            self.render_node(tree, child, depth + 1, in_main, in_opening, in_navigation);
        }
        self.finish_render_line(line_index, actionable, in_opening, has_page_outline);
    }

    fn has_unmasked_text(&self, tree: &AxTree<'_>, node: &AxNode) -> bool {
        !should_drop(node)
            && !self.is_masked(node)
            && ((!node.ignored
                && ax_value_string(node.name.as_ref()).is_some_and(|name| !name.trim().is_empty()))
                || tree
                    .children(node)
                    .any(|child| self.has_unmasked_text(tree, child)))
    }

    fn is_masked(&self, node: &AxNode) -> bool {
        node.backend_dom_node_id
            .is_some_and(|id| self.masked_backend_nodes.contains(&id))
    }

    fn finish_render_line(
        &mut self,
        line_index: usize,
        mut has_interactive: bool,
        mut has_opening: bool,
        mut has_page_outline: bool,
    ) {
        let subtree_end = self.lines.len();
        let mut subtree_weight = self.lines[line_index].text.len();
        let mut child_index = line_index + 1;
        while child_index < subtree_end {
            let child = self.lines[child_index]
                .meta
                .as_ref()
                .expect("child line has been rendered");
            subtree_weight += child.subtree_weight;
            has_interactive |= child.has_interactive;
            has_opening |= child.has_opening;
            has_page_outline |= child.has_page_outline;
            child_index = child.subtree_end;
        }
        self.lines[line_index].meta = Some(RenderLineMeta {
            subtree_end,
            subtree_nodes: subtree_end - line_index,
            subtree_weight,
            has_interactive,
            has_opening,
            has_page_outline,
        });
    }
}

/// Format an element reference: snapshot identity, then index. The token is
/// the model-facing handle — parsing it back is `parse_reference_snapshot`.
pub fn element_reference(snapshot_seq: u64, index: usize) -> String {
    format!("s{snapshot_seq}e{index}")
}

/// The snapshot sequence a reference token was issued from, when the token
/// carries one. A malformed token reads as None — callers treat it as an
/// unknown reference, never as current.
pub fn parse_reference_snapshot(reference: &str) -> Option<u64> {
    let rest = reference.strip_prefix('s')?;
    let split = rest.find('e')?;
    let (seq, index) = rest.split_at(split);
    let digits = &index[1..];
    if seq.is_empty() || digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    seq.parse().ok()
}

fn snapshot_header(url: &str, title: &str, snapshot_seq: u64) -> Vec<RenderLine> {
    [
        format!("url: {url}"),
        format!("title: {title}"),
        format!("snapshot: {snapshot_seq}"),
        String::new(),
    ]
    .into_iter()
    .map(|text| RenderLine {
        text,
        depth: 0,
        meta: None,
    })
    .collect()
}

struct AxTree<'a> {
    by_id: HashMap<&'a AxNodeId, &'a AxNode>,
    by_parent: HashMap<&'a AxNodeId, Vec<&'a AxNode>>,
}

impl<'a> AxTree<'a> {
    fn new(nodes: &'a [AxNode]) -> Self {
        let mut by_id = HashMap::with_capacity(nodes.len());
        let mut by_parent: HashMap<_, Vec<_>> = HashMap::new();
        for node in nodes {
            by_id.entry(&node.node_id).or_insert(node);
            if let Some(parent) = &node.parent_id {
                by_parent.entry(parent).or_default().push(node);
            }
        }
        Self { by_id, by_parent }
    }

    fn children(&self, node: &'a AxNode) -> impl Iterator<Item = &'a AxNode> + '_ {
        let listed = node
            .child_ids
            .iter()
            .flatten()
            .filter_map(|id| self.by_id.get(id).copied());
        let inferred = if node.child_ids.is_none() {
            self.by_parent.get(&node.node_id)
        } else {
            None
        };
        listed.chain(inferred.into_iter().flatten().copied())
    }
}

fn should_drop(node: &AxNode) -> bool {
    ax_value_string(node.role.as_ref()).is_some_and(|role| role == "InlineTextBox")
}

fn is_actionable(node: &AxNode, role: &str) -> bool {
    const ROLES: &[&str] = &[
        "button",
        "link",
        "textbox",
        "checkbox",
        "radio",
        "combobox",
        "option",
        "slider",
        "tab",
        "menuitem",
        "switch",
        "searchbox",
        "spinbutton",
    ];
    ROLES.contains(&role) || property_bool(node, "focusable").unwrap_or(false)
}

fn has_interesting_state(node: &AxNode) -> bool {
    [
        "checked",
        "disabled",
        "selected",
        "expanded",
        "required",
        "invalid",
        "focusable",
    ]
    .iter()
    .any(|name| property_value(node, name).is_some())
}

fn state_text(node: &AxNode, mask_value: bool, secrets: &[String]) -> String {
    let mut states = Vec::new();
    for name in [
        "checked", "disabled", "selected", "expanded", "required", "invalid",
    ] {
        if let Some(value) = property_value(node, name) {
            match value.as_bool() {
                Some(true) => states.push(name.to_string()),
                Some(false) => {}
                None => {
                    let mut value = short_json(value);
                    mask_browser_text(&mut value, secrets);
                    states.push(format!("{name}={value}"));
                }
            }
        }
    }
    if mask_value {
        states.push("value=\"[masked]\"".to_string());
    } else if let Some(mut value) = ax_value_string(node.value.as_ref())
        && !value.is_empty()
    {
        mask_browser_text(&mut value, secrets);
        states.push(format!("value=\"{}\"", escape_text(&value)));
    }
    if states.is_empty() {
        String::new()
    } else {
        format!("[{}]", states.join(", "))
    }
}

fn property_bool(node: &AxNode, name: &str) -> Option<bool> {
    property_value(node, name).and_then(serde_json::Value::as_bool)
}

fn property_value<'a>(node: &'a AxNode, name: &str) -> Option<&'a serde_json::Value> {
    node.properties
        .as_ref()?
        .iter()
        .find(|property| property_name(property) == name)
        .and_then(|property| property.value.value.as_ref())
}

fn property_name(property: &AxProperty) -> &'static str {
    match property.name {
        AxPropertyName::Checked => "checked",
        AxPropertyName::Disabled => "disabled",
        AxPropertyName::Selected => "selected",
        AxPropertyName::Expanded => "expanded",
        AxPropertyName::Required => "required",
        AxPropertyName::Invalid => "invalid",
        AxPropertyName::Focusable => "focusable",
        _ => "",
    }
}

fn ax_value_string(value: Option<&AxValue>) -> Option<String> {
    match value?.value.as_ref()? {
        serde_json::Value::String(text) => Some(text.clone()),
        serde_json::Value::Bool(value) => Some(value.to_string()),
        serde_json::Value::Number(value) => Some(value.to_string()),
        other => Some(short_json(other)),
    }
}

fn short_json(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(text) => escape_text(text),
        _ => value.to_string(),
    }
}

fn escape_text(text: &str) -> String {
    text.replace('\\', "\\\\").replace('"', "\\\"")
}

fn join_render_lines(lines: &[RenderLine]) -> String {
    lines
        .iter()
        .map(|line| line.text.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn truncate_snapshot(
    lines: &[RenderLine],
    full_bytes: usize,
    max_bytes: usize,
    priority: SnapshotPriority,
) -> String {
    let mut rendered = lines
        .iter()
        .map(|line| Some(Cow::Borrowed(line.text.as_str())))
        .collect::<Vec<_>>();
    let mut remaining_bytes = full_bytes;
    let mut candidates = lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| {
            let meta = line.meta.as_ref()?;
            (line.depth > 0 && meta.subtree_nodes > 1 && !meta.has_opening).then_some(
                ElisionCandidate {
                    index,
                    depth: line.depth,
                    subtree_weight: meta.subtree_weight,
                    has_interactive: meta.has_interactive,
                    has_page_outline: meta.has_page_outline,
                },
            )
        })
        .collect::<Vec<_>>();

    // The lead stays readable. Outline priority preserves headings and
    // navigation before ordinary article links.
    candidates.sort_by_key(|candidate| {
        (
            priority == SnapshotPriority::PageOutline && candidate.has_page_outline,
            candidate.has_interactive,
            std::cmp::Reverse(candidate.depth),
            std::cmp::Reverse(candidate.subtree_weight),
        )
    });

    for candidate in candidates {
        if remaining_bytes <= max_bytes {
            break;
        }
        let line = &lines[candidate.index];
        if rendered[candidate.index].is_none() {
            continue;
        }
        let meta = line.meta.as_ref().expect("candidate is a rendered node");
        let replacement = format!(
            "{}... ({} nodes elided - full snapshot saved)",
            "  ".repeat(line.depth),
            meta.subtree_nodes - 1
        );
        let subtree = &mut rendered[candidate.index..meta.subtree_end];
        // Earlier elisions may have shortened this subtree. Compare against
        // what is still visible, including the line breaks that would go.
        let visible_bytes: usize = subtree.iter().flatten().map(|line| line.len() + 1).sum();
        if visible_bytes <= replacement.len() + 1 {
            continue;
        }
        remaining_bytes -= visible_bytes - (replacement.len() + 1);
        subtree[0] = Some(Cow::Owned(replacement));
        subtree[1..].fill(None);
    }

    let output = rendered
        .iter()
        .flatten()
        .map(|line| line.as_ref())
        .collect::<Vec<_>>()
        .join("\n");
    if output.len() <= max_bytes {
        return output;
    }
    tail_truncate(&output, max_bytes)
}

#[derive(Debug, Clone)]
struct ElisionCandidate {
    index: usize,
    depth: usize,
    subtree_weight: usize,
    has_interactive: bool,
    has_page_outline: bool,
}

/// The one over-budget truncation contract both snapshot paths share — the
/// accessibility renderer's final stage and the DOM fallback alike: reserve
/// the marker, cut at a UTF-8 boundary, and say plainly that the full
/// snapshot was saved. Keeping a second inline truncation beside this one is
/// how the two contracts drift apart.
pub(crate) fn tail_truncate(full: &str, max_bytes: usize) -> String {
    let marker = "\n... (snapshot truncated - full snapshot saved)";
    let budget = max_bytes.saturating_sub(marker.len());
    let mut end = budget.min(full.len());
    while !full.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{}", &full[..end], marker)
}

#[cfg(test)]
mod tests {
    use chromiumoxide::cdp::browser_protocol::accessibility::{
        AxNode, AxProperty, AxPropertyName, AxValue, AxValueType,
    };
    use chromiumoxide::cdp::browser_protocol::dom::BackendNodeId;

    use super::*;

    #[test]
    fn renders_refs_for_actionable_nodes_only() {
        let nodes = vec![
            node("1", None, "RootWebArea", "Example", None, &["2", "3", "4"]),
            node("2", Some("1"), "heading", "Sign in", None, &[]),
            node("3", Some("1"), "textbox", "Username", Some(10), &[]),
            node("4", Some("1"), "button", "Submit", Some(11), &[]),
        ];
        let rendered = render_snapshot(
            &nodes,
            "http://fixture/",
            "Fixture",
            1,
            10_000,
            &HashSet::new(),
        );
        assert!(rendered.output.contains("- textbox \"Username\" ref=s1e1"));
        assert!(rendered.output.contains("- button \"Submit\" ref=s1e2"));
        assert_eq!(rendered.refs.len(), 2);
        // The token round-trips its issuing snapshot.
        assert_eq!(parse_reference_snapshot("s1e1"), Some(1));
    }

    #[test]
    fn snapshot_masks_a_secret_before_the_byte_limit_cuts_through_it() {
        let prefix = "Visible before the secret ";
        let secret = "CUT-THROUGH-ME".repeat(16);
        let name = format!("{prefix}{secret} {}", "after ".repeat(40));
        let nodes = [
            node("1", None, "RootWebArea", "Example", None, &["2"]),
            node("2", Some("1"), "button", &name, Some(10), &[]),
        ];
        let prepare = |secrets: &[String]| {
            prepare_snapshot(
                &nodes,
                "https://fixture/",
                "Example",
                1,
                &HashSet::new(),
                secrets,
            )
            .finish(180, SnapshotPriority::default())
        };
        let unmasked = prepare(&[]);
        assert!(unmasked.output.contains("CUT-THROUGH-ME"));
        assert!(!unmasked.output.contains(&secret));

        let masked = prepare(&[secret]);
        assert!(masked.output.contains("[REDACTED_SECRET]"));
        assert!(!masked.output.contains("CUT-THROUGH-ME"));
        assert!(!masked.full_output.unwrap().contains("CUT-THROUGH-ME"));
        assert!(!masked.refs["s1e1"].name.contains("CUT-THROUGH-ME"));
    }

    #[test]
    fn over_budget_snapshot_preserves_late_interactive_refs() {
        let mut nodes = vec![node(
            "1",
            None,
            "RootWebArea",
            "Example",
            None,
            &["2", "5", "6"],
        )];
        nodes.extend([
            node("2", Some("1"), "section", "Long article", None, &["3"]),
            node("3", Some("2"), "paragraph", "Intro", None, &["4"]),
            node(
                "4",
                Some("3"),
                "StaticText",
                &"Long non-interactive copy. ".repeat(80),
                None,
                &[],
            ),
            node("5", Some("1"), "link", "Useful late link", Some(50), &[]),
            node("6", Some("1"), "button", "Final action", Some(51), &[]),
        ]);

        let rendered = render_snapshot(
            &nodes,
            "http://fixture/",
            "Fixture",
            1,
            360,
            &HashSet::new(),
        );

        assert!(
            rendered.output.contains("Useful late link"),
            "late interactive link vanished from truncated snapshot:\n{}",
            rendered.output
        );
        assert!(
            rendered.output.contains("Final action"),
            "late interactive button vanished from truncated snapshot:\n{}",
            rendered.output
        );
        assert!(
            rendered.output.contains("ref=s1e1") && rendered.output.contains("ref=s1e2"),
            "interactive refs should remain visible after truncation:\n{}",
            rendered.output
        );
        assert!(
            rendered.output.contains("nodes elided"),
            "over-budget snapshot should mark elided subtrees in place:\n{}",
            rendered.output
        );
        assert!(
            rendered.full_output.is_some(),
            "full snapshot should still spill"
        );
    }

    #[test]
    fn snapshot_priority_changes_which_group_survives_elision() {
        let navigation_children = (4..13).map(|id| id.to_string()).collect::<Vec<_>>();
        let related_children = (13..23).map(|id| id.to_string()).collect::<Vec<_>>();
        let mut nodes = vec![
            node("1", None, "RootWebArea", "Example", None, &["2", "3"]),
            node(
                "2",
                Some("1"),
                "navigation",
                "Contents",
                None,
                &navigation_children
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
            ),
            node(
                "3",
                Some("1"),
                "section",
                "Related articles",
                None,
                &related_children
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
            ),
            node("4", Some("2"), "button", "Show contents", Some(4), &[]),
        ];
        for id in &navigation_children[1..] {
            nodes.push(node(
                id,
                Some("2"),
                "StaticText",
                &"Details. ".repeat(9),
                None,
                &[],
            ));
        }
        for (i, id) in (13..23).zip(&related_children) {
            nodes.push(node(
                id,
                Some("3"),
                "link",
                &format!("Related article {i}"),
                Some(i),
                &[],
            ));
        }

        let render = |priority| {
            prepare_snapshot(
                &nodes,
                "https://fixture/",
                "Example",
                1,
                &HashSet::new(),
                &[],
            )
            .finish(1_000, priority)
        };
        let outline = render(SnapshotPriority::PageOutline);
        let interactive = render(SnapshotPriority::Interactive);
        assert!(outline.output.contains("Show contents"));
        assert!(!interactive.output.contains("Show contents"));
        assert!(interactive.output.contains("Related article 22"));
        assert_eq!(outline.full_output, interactive.full_output);
        assert_eq!(outline.refs, interactive.refs);
    }

    #[test]
    fn over_budget_opening_skips_paragraphs_without_text() {
        // Chromium exposes `<p>&nbsp;</p>` and `<p><br></p>` as paragraphs.
        let lead = "Herons are long-legged freshwater and coastal birds.";
        let nodes = vec![
            node("1", None, "RootWebArea", "Heron", None, &["2"]),
            node("2", Some("1"), "main", "", None, &["3", "5", "7", "9"]),
            node("3", Some("2"), "paragraph", "", None, &["4"]),
            node("4", Some("3"), "StaticText", " ", None, &[]),
            node("5", Some("2"), "paragraph", "", None, &["6"]),
            node("6", Some("5"), "LineBreak", "\n", None, &[]),
            node("7", Some("2"), "paragraph", "", None, &["8"]),
            node("8", Some("7"), "StaticText", lead, None, &[]),
            node("9", Some("2"), "paragraph", "", None, &["10"]),
            node(
                "10",
                Some("9"),
                "StaticText",
                &"Later discussion. ".repeat(40),
                None,
                &[],
            ),
        ];
        let rendered = render_snapshot(&nodes, "http://fixture/", "Heron", 1, 300, &HashSet::new());
        assert!(
            rendered.output.contains(lead),
            "the lead was elided behind an empty paragraph:\n{}",
            rendered.output
        );
    }

    #[test]
    fn masked_text_does_not_claim_the_opening() {
        let lead = "Herons wait in shallow water.";
        let nodes = vec![
            node("1", None, "RootWebArea", "Herons", None, &["2"]),
            node("2", Some("1"), "main", "", None, &["3", "6", "8"]),
            node("3", Some("2"), "paragraph", "", None, &["4"]),
            node("4", Some("3"), "generic", "", Some(15), &["5"]),
            node("5", Some("4"), "StaticText", "Suppressed text", None, &[]),
            node("6", Some("2"), "paragraph", "", None, &["7"]),
            node("7", Some("6"), "StaticText", lead, None, &[]),
            node("8", Some("2"), "paragraph", "", None, &["9"]),
            node(
                "9",
                Some("8"),
                "StaticText",
                &"Later prose. ".repeat(80),
                None,
                &[],
            ),
        ];
        let snapshot = render_snapshot(
            &nodes,
            "http://fixture/",
            "Herons",
            1,
            260,
            &HashSet::from([BackendNodeId::new(15)]),
        );
        assert!(snapshot.output.contains(lead), "{}", snapshot.output);
        let full = snapshot.full_output.expect("full snapshot");
        assert_eq!(full.matches(lead).count(), 1, "{full}");
        assert!(!full.contains("Suppressed text"), "{full}");
    }

    #[test]
    fn over_budget_article_keeps_its_opening() {
        let nodes: Vec<AxNode> =
            serde_json::from_str(include_str!("../../tests/fixtures/browser/ax/article.json"))
                .expect("article AX fixture");
        let rendered = render_snapshot(
            &nodes,
            "https://fixture.local/article",
            "Heron",
            1,
            650,
            &HashSet::new(),
        );
        assert!(rendered.output.contains("Herons are long-legged, long-necked freshwater and coastal birds in the family Ardeidae."), "article opening was elided:\n{}", rendered.output);
        assert_eq!(
            rendered.output.trim_end(),
            include_str!("../../tests/fixtures/browser/ax/article-over-budget.rendered").trim_end()
        );
        assert!(rendered.output.len() <= 650);
        assert!(
            rendered
                .full_output
                .as_ref()
                .expect("full snapshot spill")
                .contains("Detailed discussion")
        );
        assert!(rendered.output.contains("ref=s1e3"), "article link lost");
    }

    #[test]
    fn over_budget_chromium_article_keeps_its_opening() {
        // Chromium Accessibility.getFullAXTree for /wiki/Heron, 2026-10-16.
        // Pruned sibling branches and their childIds only: the ignored wrappers,
        // infobox paragraphs before the lead, and split inline text are intact.
        let nodes: Vec<AxNode> = serde_json::from_str(include_str!(
            "../../tests/fixtures/browser/ax/heron-chromium.json"
        ))
        .expect("Chromium article AX fixture");
        let rendered = render_snapshot(
            &nodes,
            "https://en.wikipedia.org/wiki/Heron",
            "Heron - Wikipedia",
            1,
            6_000,
            &HashSet::new(),
        );
        // Compare with the independently captured paragraph, joining the quoted
        // node names because inline links split the prose into separate lines.
        let paragraph = "Herons are long-legged, long-necked, freshwater and coastal birds \
            in the family Ardeidae, with 75 recognised species, some of which are \
            referred to as egrets or bitterns rather than herons. Members of the \
            genus Botaurus are referred to as bitterns, and, together with the \
            zigzag heron, or zigzag bittern, in the monotypic genus Zebrilus, form \
            a monophyletic group, Botaurinae, within the Ardeidae family. Egrets \
            do not form a biologically distinct group from herons, and tend to \
            be named differently because they are mainly white or have decorative \
            plumes in breeding plumage. Herons, by evolutionary adaptation, have \
            long beaks.";
        let names = rendered.output.lines().filter_map(|line| {
            let start = line.find('"')?;
            serde_json::Deserializer::from_str(&line[start..])
                .into_iter::<String>()
                .next()?
                .ok()
        });
        let rendered_text: String = names
            .flat_map(|name| {
                name.chars()
                    .filter(|c| !c.is_whitespace())
                    .collect::<Vec<_>>()
            })
            .collect();
        let expected: String = paragraph.chars().filter(|c| !c.is_whitespace()).collect();
        assert!(
            rendered_text.contains(&expected),
            "article opening was elided or incomplete:\n{}",
            rendered.output
        );
        assert!(rendered.output.len() <= 6_000);
        assert!(
            rendered
                .output
                .contains("nodes elided - full snapshot saved")
        );
        assert!(rendered.full_output.is_some(), "full snapshot must spill");
    }

    #[test]
    fn shared_tail_truncation_reserves_its_marker_at_a_char_boundary() {
        // Both snapshot paths — the accessibility renderer's final stage and
        // the DOM fallback — cut through this one contract.
        let full = "héllo wörld ".repeat(100);
        let cut = tail_truncate(&full, 120);
        assert!(cut.len() <= 120);
        assert!(cut.ends_with("... (snapshot truncated - full snapshot saved)"));
        assert!(full.starts_with(cut.split('\n').next().unwrap()));

        let short = tail_truncate("tiny", 120);
        assert!(short.ends_with("... (snapshot truncated - full snapshot saved)"));
    }

    #[test]
    fn reference_tokens_carry_and_yield_their_issuing_snapshot() {
        assert_eq!(element_reference(7, 3), "s7e3");
        assert_eq!(parse_reference_snapshot("s7e3"), Some(7));
        // Malformed tokens read as unknown, never as current.
        assert_eq!(parse_reference_snapshot("e3"), None);
        assert_eq!(parse_reference_snapshot("s7e"), None);
        assert_eq!(parse_reference_snapshot("se3"), None);
        assert_eq!(parse_reference_snapshot("s7x3"), None);
    }

    fn node(
        id: &str,
        parent: Option<&str>,
        role: &str,
        name: &str,
        backend: Option<i64>,
        children: &[&str],
    ) -> AxNode {
        let mut node = AxNode::new(id.to_string(), false);
        node.parent_id = parent.map(|id| id.to_string().into());
        node.role = Some(value(role));
        node.name = Some(value(name));
        node.backend_dom_node_id = backend.map(BackendNodeId::new);
        node.properties = Some(vec![AxProperty::new(
            AxPropertyName::Focusable,
            AxValue {
                r#type: AxValueType::Boolean,
                value: Some(serde_json::json!(backend.is_some())),
                related_nodes: None,
                sources: None,
            },
        )]);
        if !children.is_empty() {
            node.child_ids = Some(children.iter().map(|id| (*id).to_string().into()).collect());
        }
        node
    }

    fn value(text: &str) -> AxValue {
        AxValue {
            r#type: AxValueType::String,
            value: Some(serde_json::json!(text)),
            related_nodes: None,
            sources: None,
        }
    }
}
