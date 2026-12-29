//! The hash a workflow journal entry records of the host call it answers.

use sha2::{Digest, Sha384};

/// Hash a canonical JSON host-call request for durable replay matching.
///
/// Object keys are hashed in sorted order whatever order the request was
/// built in, so the hash depends on the request's content alone — never on
/// how `serde_json` happens to order a map. A recorded result answers a
/// replayed call only where the call's hash is its entry's, so the hash
/// protects what a run does on replay and is SHA-384.
pub use canonical_json_hash as journal_args_hash;

/// Lowercase hex SHA-384 of a JSON value with sorted object keys.
pub fn canonical_json_hash(request: &serde_json::Value) -> String {
    Sha384::digest(canonical_json_bytes(request))
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// `value` serialised with every object's keys in sorted order.
pub fn canonical_json_bytes(value: &serde_json::Value) -> Vec<u8> {
    serde_json::to_vec(&canonical(value)).expect("JSON values always serialise")
}

fn canonical(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            serde_json::Value::Object(
                keys.into_iter()
                    .map(|key| (key.clone(), canonical(&map[key])))
                    .collect(),
            )
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(canonical).collect())
        }
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_replay_hash_ignores_the_order_keys_were_inserted_in() {
        let mut first = serde_json::Map::new();
        first.insert("prompt".into(), serde_json::json!("draft"));
        first.insert(
            "options".into(),
            serde_json::json!({"model": "m", "effort": "low"}),
        );
        let mut second = serde_json::Map::new();
        second.insert(
            "options".into(),
            serde_json::json!({"effort": "low", "model": "m"}),
        );
        second.insert("prompt".into(), serde_json::json!("draft"));
        assert_eq!(
            journal_args_hash(&serde_json::Value::Object(first)),
            journal_args_hash(&serde_json::Value::Object(second))
        );
        assert_ne!(
            journal_args_hash(&serde_json::json!({"prompt": "draft"})),
            journal_args_hash(&serde_json::json!({"prompt": "final"}))
        );
    }
}
