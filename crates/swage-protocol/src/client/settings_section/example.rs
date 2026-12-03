//! A nested declaration serves as an optional table or a named map entry.

use super::SettingsSection;
use std::collections::BTreeMap;

crate::settings_section! {
    section "search" as Endpoint / PartialEndpoint {
        /// Backend that answers search requests.
        provider_type: String = "searxng".into() => {
            label: "Search provider", levels: [Global, Topic], choices: ["searxng"]
        },
        /// Address of the search backend.
        base_url: String = String::new() => { label: "Base URL", levels: [Global, Topic] },
        /// How long a request can wait. Leave blank to use the backend timer.
        timeout: Option<u32> = None => {
            label: "Timeout in seconds", levels: [Global, Topic], range: (1, 60)
        },
    }
}

crate::settings_section! {
    section "connections" as Connections / PartialConnections {
        /// Connection used for searches.
        search: Option<Endpoint> = None => { label: "Search connection", levels: [Global, Topic] },
        /// Connections available by name.
        endpoints: BTreeMap<String, Endpoint> = BTreeMap::new() => {
            label: "Named connections", levels: [Global, Topic]
        },
        /// Connection names in each group.
        groups: BTreeMap<String, Vec<String>> = BTreeMap::new() => {
            label: "Connection groups", levels: [Global, Topic]
        },
    }
}

#[test]
fn a_partial_table_inherits_fields_and_a_named_item_carries_its_rules() {
    use serde_json::{from_value, json};

    let base = from_value::<PartialConnections>(json!({
        "search": {"timeout": 10, "base_url": "http://localhost"},
        "groups": {"local": ["search"]}
    }))
    .unwrap();
    let child = from_value(json!({
        "search": {"timeout": null},
        "endpoints": {"other": {"provider_type": "unknown"}},
        "groups": {"remote": ["other"]}
    }))
    .unwrap();
    let resolved = base.overlay(child).resolve();
    let search = resolved.search.as_ref().unwrap();
    assert_eq!(search.base_url, "http://localhost");
    assert_eq!(search.timeout, None);
    assert_eq!(resolved.groups.len(), 2);
    assert_eq!(
        resolved.problems()[0].field,
        "endpoints.other.provider_type"
    );

    let schema = schemars::generate::SchemaSettings::draft2020_12()
        .with(|settings| settings.inline_subschemas = true)
        .into_generator()
        .into_root_schema_for::<Connections>()
        .to_value();
    let item = &schema["properties"]["endpoints"]["additionalProperties"];
    assert_eq!(
        item["properties"]["provider_type"]["enum"],
        json!(["searxng"])
    );
    assert_eq!(item["properties"]["timeout"]["maximum"], 60);
    assert_eq!(
        schema["properties"]["groups"]["additionalProperties"]["items"]["type"],
        "string"
    );
}
