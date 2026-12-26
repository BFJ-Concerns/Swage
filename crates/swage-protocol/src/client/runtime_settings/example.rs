//! A single file table and read member can have two save routes.

use super::save::{GeneralSettingsSave, declare_section};
use crate::client::settings::{ApprovalTimeoutPolicy, ContextTransferField, RequireApprovalEntry};
use crate::client::settings_section::SettingsSection;
use std::collections::BTreeMap;

declare_section! {
    section forwarding as Forwarding / PartialForwarding {
        /// Fallback action when an answer is late.
        policy: Option<ApprovalTimeoutPolicy> = None => {
            label: "Fallback action", levels: [Global, Topic]
        },
        /// Message roles to forward.
        roles: Vec<ContextTransferField> = vec![] => {
            label: "Message roles", levels: [Global, Topic]
        },
        /// Named sets of roles.
        groups: BTreeMap<String, Vec<ContextTransferField>> = BTreeMap::new(),
    }
    scoped_security {
        /// Operations that need a person's approval.
        approvals: Vec<RequireApprovalEntry> = vec![] => {
            label: "Require approval", levels: [Global, Topic]
        },
    } update ForwardingUpdate / PartialForwardingUpdate
}

declare_section! {
    section exchange as Exchange / PartialExchange {
        enabled: bool = true,
    }
    flatten { forwarding: Forwarding => ForwardingUpdate }
    update ExchangeUpdate / PartialExchangeUpdate
}

#[test]
fn file_and_save_accept_the_enum_names_and_general_saves_preserve_scoped_values() {
    use serde_json::{from_value, json};

    let schema = schemars::generate::SchemaSettings::draft2020_12()
        .with(|s| s.inline_subschemas = true)
        .into_generator()
        .into_root_schema_for::<Exchange>()
        .to_value();
    let fields = &schema["properties"];
    assert!(fields.get("forwarding").is_none());
    assert_eq!(
        Exchange::SCHEMA.field("roles"),
        Forwarding::SCHEMA.field("roles")
    );
    assert!(Exchange::SCHEMA.field("forwarding").is_none());
    assert_eq!(
        fields["policy"]["enum"],
        json!(["reject", "interrupt", null])
    );
    assert_eq!(
        fields["roles"]["items"]["enum"],
        json!(["system", "user", "assistant"])
    );
    assert_eq!(
        fields["approvals"]["x-settings-save-route"],
        "scoped_security"
    );

    for invalid in [
        json!({"enabled": true, "groups": {}, "policy": "unknown", "roles": []}),
        json!({"enabled": true, "groups": {}, "policy": null, "roles": ["operator"]}),
        json!({"enabled": true, "groups": {}, "policy": null, "roles": [{"user": null}]}),
    ] {
        assert!(from_value::<PartialExchange>(invalid.clone()).is_err());
        assert!(from_value::<ExchangeUpdate>(invalid).is_err());
    }
    let general = json!({"enabled": true, "groups": {}, "policy": "interrupt", "roles": ["user"]});
    let update = from_value::<ExchangeUpdate>(general.clone()).unwrap();
    let mut with_scoped = general;
    with_scoped["approvals"] = json!(["shell"]);
    assert!(from_value::<ExchangeUpdate>(with_scoped.clone()).is_err());
    assert!(from_value::<Exchange>(with_scoped).is_ok());
    assert!(from_value::<PartialExchange>(json!({"forwarding": {"roles": []}})).is_err());
    let mut file = from_value::<PartialExchange>(json!({
        "policy": null, "roles": [], "approvals": ["shell", {"tool": "write", "timeout": 5}]
    }))
    .unwrap();
    let mut running = file.clone().resolve();
    let approvals = running.forwarding.approvals.clone();
    assert_eq!(approvals[0].tool_name(), "shell");
    assert_eq!(approvals[1].tool_name(), "write");
    let before = running.clone();
    update.apply(&mut running);
    for approvals in [None, Some(approvals.clone())] {
        file.forwarding.approvals = approvals.clone();
        file.write_changes(&before, &running);
        assert_eq!(file.forwarding.approvals, approvals);
    }
    assert_eq!(
        running.forwarding.policy,
        Some(ApprovalTimeoutPolicy::Interrupt)
    );
    assert_eq!(running.forwarding.approvals, approvals);
    assert_eq!(
        file.resolve().forwarding.roles,
        [ContextTransferField::User]
    );
}

#[test]
fn flattened_fields_keep_their_own_overlay_rules() {
    use serde_json::{from_value, json, to_value};

    let base = from_value::<PartialExchange>(json!({
        "enabled": false,
        "roles": ["user", "assistant"],
        "groups": {"chat": ["user"], "instructions": ["system"]}
    }))
    .unwrap();
    let child = from_value(json!({
        "roles": [],
        "groups": {"chat": ["assistant"]}
    }))
    .unwrap();
    let merged = to_value(base.overlay(child)).unwrap();
    assert_eq!(
        merged,
        json!({
            "enabled": false,
            "roles": [],
            "groups": {"chat": ["assistant"], "instructions": ["system"]}
        })
    );
}
