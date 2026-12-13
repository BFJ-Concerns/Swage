use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use swage_core::secret_masking::{mask_json_strings, mask_record_text};
use swage_protocol::client::context::AssemblyReport;

#[derive(Deserialize, Serialize)]
struct Snapshot {
    #[serde(flatten)]
    assembly: AssemblyReport,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    selection: Option<crate::DelegatedSelection>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

pub(in crate::sqlite) fn mask(report_json: &mut String, secrets: &[String]) {
    let _ = prepare_for_store(report_json, secrets);
}

/// Mask `report_json` in place without rewriting unchanged JSON (so SQLite's
/// `IS NOT` trigger comparison does not fire a redundant second pass on key
/// reordering), and return the masked turn facts when `report_json` parsed
/// as a typed [`Snapshot`].
pub(super) fn prepare_for_store(
    report_json: &mut String,
    secrets: &[String],
) -> Option<super::TurnFacts> {
    if secrets.is_empty() {
        return None;
    }
    let Ok(mut snapshot) = serde_json::from_str::<Snapshot>(report_json) else {
        mask_record_text(report_json, secrets);
        return None;
    };
    let history_compacted = snapshot.assembly.compaction_applied.iter().any(|record| {
        matches!(record.element.as_str(), "history" | "agent_history")
            && record.messages_removed > 0
    });
    let mut changed = crate::mask_context_report_changed(&mut snapshot.assembly, secrets);
    if let Some(selection) = &mut snapshot.selection {
        changed |= selection.mask_content(secrets);
    }
    let mut extra = Value::Object(std::mem::take(&mut snapshot.extra));
    changed |= mask_json_strings(&mut extra, secrets);
    if let Value::Object(extra) = extra {
        snapshot.extra = extra;
    }
    if changed {
        *report_json = serde_json::to_string(&snapshot).expect("masked snapshot serialises");
    }
    let skills = &snapshot.assembly.loaded_skills;
    Some(super::TurnFacts {
        history_compacted,
        loaded_skills: (!skills.is_empty())
            .then(|| serde_json::to_string(skills).expect("skill names serialise")),
    })
}
