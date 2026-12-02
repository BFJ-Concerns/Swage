//! A single file table and read member can have two save routes.

use super::save::{GeneralSettingsSave, declare_section};
use crate::client::settings::{ApprovalTimeoutPolicy, ContextTransferField};

declare_section! {
    section exchange in "automation" as Exchange / PartialExchange {
        /// Fallback action when an answer is late.
        policy: Option<ApprovalTimeoutPolicy> = None => {
            label: "Fallback action", levels: [Global, Topic]
        },
        /// Message roles to forward.
        roles: Vec<ContextTransferField> = vec![] => {
            label: "Message roles", levels: [Global, Topic]
        },
    }
    scoped_security {
        /// Operations that need a person's approval.
        approvals: Vec<String> = vec![] => {
            label: "Require approval", levels: [Global, Topic]
        },
    } update ExchangeUpdate / PartialExchangeUpdate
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
        json!({"policy": "unknown", "roles": []}),
        json!({"policy": null, "roles": ["operator"]}),
        json!({"policy": null, "roles": [{"user": null}]}),
    ] {
        assert!(from_value::<PartialExchange>(invalid.clone()).is_err());
        assert!(from_value::<ExchangeUpdate>(invalid).is_err());
    }
    let general = json!({"policy": "interrupt", "roles": ["user"]});
    let update = from_value::<ExchangeUpdate>(general.clone()).unwrap();
    let mut with_scoped = general;
    with_scoped["approvals"] = json!(["shell"]);
    assert!(from_value::<ExchangeUpdate>(with_scoped).is_err());
    let mut file = from_value::<PartialExchange>(json!({
        "policy": null, "roles": [], "approvals": ["shell"]
    }))
    .unwrap();
    let mut running = file.clone().resolve();
    for approvals in [None, Some(vec!["shell".into()])] {
        file.approvals = approvals.clone();
        GeneralSettingsSave::<Exchange>::write_to(update.clone(), &mut file);
        assert_eq!(file.approvals, approvals);
    }
    update.apply(&mut running);
    assert_eq!(running.policy, Some(ApprovalTimeoutPolicy::Interrupt));
    assert_eq!(running.approvals, ["shell"]);
    assert_eq!(file.resolve().roles, [ContextTransferField::User]);
}
