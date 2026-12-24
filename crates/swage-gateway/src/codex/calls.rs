//! The calls Codex's model makes that Codex announces no item for.
//!
//! Codex says what it did as items, but not all of it: a command its sandbox
//! stopped as it started, and a patch it could not apply, are answered to its
//! model and announced to nobody. A thread started with raw events also says
//! what passed between Codex and its model, which has every call and the
//! answer to it.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

/// A thread, and the id of a call or item on it. An item that shows a call
/// has the call's id.
type Key = (String, String);

#[derive(Default)]
pub(super) struct ModelCalls {
    announced: HashSet<Key>,
    unanswered: HashMap<Key, Value>,
}

fn key(params: &Value, id_path: &str) -> Option<Key> {
    Some((
        params["threadId"].as_str()?.to_owned(),
        params.pointer(id_path)?.as_str()?.to_owned(),
    ))
}

impl ModelCalls {
    /// Note the item `params` announces.
    pub(super) fn announced(&mut self, params: &Value) {
        self.announced.extend(key(params, "/item/id"));
    }

    /// Note what passed between Codex and its model. An answer to a call no
    /// item was announced for gives the call back, with its answer as its
    /// `output`: an item is announced before the model is answered, even for
    /// a command that is still running then.
    pub(super) fn passed(&mut self, params: &Value) -> Option<Value> {
        let item = &params["item"];
        let key = key(params, "/item/call_id")?;
        let Some(output) = item.get("output") else {
            self.unanswered.insert(key, item.clone());
            return None;
        };
        let mut call = self.unanswered.remove(&key)?;
        if self.announced.contains(&key) {
            return None;
        }
        call["output"] = output.clone();
        Some(call)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_call_is_given_back_once_answered_where_no_item_showed_it() {
        let on = |thread: &str, item: Value| json!({"threadId": thread, "item": item});
        let call = |id: &str| json!({"type":"function_call","name":"exec_command","call_id":id,"arguments":"{}"});
        let answer =
            |id: &str| json!({"type":"function_call_output","call_id":id,"output":"denied"});
        let mut calls = ModelCalls::default();

        assert_eq!(calls.passed(&on("one", call("a"))), None);
        assert_eq!(calls.passed(&on("one", call("b"))), None);
        calls.announced(&on("one", json!({"id":"a","type":"commandExecution"})));
        assert_eq!(calls.passed(&on("one", answer("a"))), None);
        let mut answered = call("b");
        answered["output"] = json!("denied");
        assert_eq!(calls.passed(&on("one", answer("b"))), Some(answered));

        // Another thread's call of the same id is another call.
        assert_eq!(calls.passed(&on("two", call("a"))), None);
        assert!(calls.passed(&on("two", answer("a"))).is_some());
        // Words of the model's are no call.
        let words = json!({"type":"message","id":"m","content":[]});
        assert_eq!(calls.passed(&on("one", words)), None);
    }
}
