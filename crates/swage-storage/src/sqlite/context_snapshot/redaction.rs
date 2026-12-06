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
    if secrets.is_empty() {
        return;
    }
    let Ok(mut snapshot) = serde_json::from_str::<Snapshot>(report_json) else {
        mask_record_text(report_json, secrets);
        return;
    };
    crate::mask_context_report(&mut snapshot.assembly, secrets);
    if let Some(selection) = &mut snapshot.selection {
        selection.mask_content(secrets);
    }
    let mut extra = Value::Object(std::mem::take(&mut snapshot.extra));
    mask_json_strings(&mut extra, secrets);
    if let Value::Object(extra) = extra {
        snapshot.extra = extra;
    }
    *report_json = serde_json::to_string(&snapshot).expect("masked snapshot serialises");
}
