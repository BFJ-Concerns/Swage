//! What Codex does for a turn, gathered into pieces for the turn to show and
//! record.
//!
//! Codex says what it did as items: one is announced as it starts and again
//! once it is finished. Two kinds of work never get that far. A command its
//! sandbox stopped as it started, and a patch it could not apply, are
//! answered to its model and announced to nobody. A thread started with raw
//! events also says what passed between Codex and its model, which has every
//! call and the answer to it. And what is under way when the turn ends, such
//! as a server left running, is announced as started and no more.

use std::collections::{BTreeMap, HashSet};

use serde_json::{Value, json};
use swage_codex::ServerEvent;

/// A thread, and the id of a call or item on it. An item that shows a call
/// has the call's id.
type Key = (String, String);

fn key(params: &Value, id_path: &str) -> Option<Key> {
    Some((
        params["threadId"].as_str()?.to_owned(),
        params.pointer(id_path)?.as_str()?.to_owned(),
    ))
}

/// What an event says of Codex's work.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Told {
    /// It has begun something, and announced an item for it.
    Began(Piece),
    /// Something of it is over.
    Over(Piece),
}

/// One thing Codex did.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Piece {
    /// The Codex thread and turn it was done on.
    pub(super) thread_id: Value,
    pub(super) turn_id: Value,
    /// The item, or the call where no item showed it. `output` is what
    /// Codex's model was told of a call without an item, or of an item that
    /// had not finished.
    pub(super) item: Value,
}

impl Piece {
    fn of(params: &Value) -> Self {
        Self {
            thread_id: params["threadId"].clone(),
            turn_id: params["turnId"].clone(),
            item: params["item"].clone(),
        }
    }

    /// Whether Codex's model called for it and Codex showed no item for it.
    pub(super) fn is_bare_call(&self) -> bool {
        self.item.get("call_id").is_some()
    }

    /// The whole of it, for the record.
    pub(super) fn recorded(&self) -> Value {
        json!({
            "codex_thread_id": self.thread_id,
            "codex_turn_id": self.turn_id,
            "item": self.item,
        })
    }

    /// The kind of item, or the name of the tool called.
    pub(super) fn summary(&self) -> &str {
        self.item["name"]
            .as_str()
            .filter(|_| self.is_bare_call())
            .or_else(|| self.item["type"].as_str())
            .unwrap_or("item")
    }
}

#[derive(Default)]
pub(super) struct Work {
    announced: HashSet<Key>,
    under_way: BTreeMap<Key, Piece>,
    unanswered: BTreeMap<Key, Piece>,
    /// Whether any item has finished.
    finished_an_item: bool,
    /// Whether anything that passed between Codex and its model was told.
    heard_the_model: bool,
    /// Whether [`Self::went_unheard`] has said that nothing was.
    said_unheard: bool,
}

impl Work {
    /// Note what `event` says of Codex's work.
    pub(super) fn note(&mut self, event: &ServerEvent) -> Option<Told> {
        let params = &event.params;
        match event.method.as_str() {
            "item/started" | "item/updated" => {
                let key = key(params, "/item/id")?;
                self.under_way.insert(key.clone(), Piece::of(params));
                self.announced
                    .insert(key)
                    .then(|| Told::Began(Piece::of(params)))
            }
            "item/fileChange/patchUpdated" => {
                let piece = self.under_way.get_mut(&key(params, "/itemId")?)?;
                piece.item["changes"] = params["changes"].clone();
                None
            }
            "item/completed" => {
                self.finished_an_item = true;
                if let Some(key) = key(params, "/item/id") {
                    self.under_way.remove(&key);
                    self.announced.insert(key);
                }
                Some(Told::Over(Piece::of(params)))
            }
            "rawResponseItem/completed" => {
                self.heard_the_model = true;
                self.passed(params).map(Told::Over)
            }
            _ => None,
        }
    }

    /// Note what passed between Codex and its model. An item is announced
    /// before the model is answered, so an answer to a call without one
    /// finishes the call.
    fn passed(&mut self, params: &Value) -> Option<Piece> {
        let key = key(params, "/item/call_id")?;
        let item = &params["item"];
        if !item["type"].as_str()?.ends_with("_output") {
            self.unanswered.insert(key, Piece::of(params));
            return None;
        }
        let output = item.get("output").unwrap_or(item);
        let call = self.unanswered.remove(&key);
        if self.announced.contains(&key) {
            if let Some(piece) = self.under_way.get_mut(&key) {
                piece.item["output"] = output.clone();
            }
            return None;
        }
        let mut call = call?;
        call.item["output"] = output.clone();
        Some(call)
    }

    /// Whether Codex got something done and told nothing of what passed
    /// between it and its model, as a Codex that no longer does would. What
    /// its sandbox stopped is then not known. Says so once.
    pub(super) fn went_unheard(&mut self) -> bool {
        let unheard = self.finished_an_item && !self.heard_the_model && !self.said_unheard;
        self.said_unheard |= unheard;
        unheard
    }

    /// The item under way that a request names as `itemId`.
    pub(super) fn asked_about(&self, params: &Value) -> Option<Value> {
        let piece = self.under_way.get(&key(params, "/itemId")?)?;
        Some(piece.item.clone())
    }

    /// Whether [`Self::take_unfinished`] would give anything.
    pub(super) fn has_unfinished(&self) -> bool {
        let mut unanswered = self.unanswered.keys();
        !self.under_way.is_empty() || unanswered.any(|key| !self.announced.contains(key))
    }

    /// Take what has started and not finished: the items as they were last
    /// announced, and the calls with neither an item nor an answer.
    pub(super) fn take_unfinished(&mut self) -> Vec<Piece> {
        let mut pieces: Vec<_> = std::mem::take(&mut self.under_way).into_values().collect();
        pieces.extend(
            std::mem::take(&mut self.unanswered)
                .into_iter()
                .filter(|(key, _)| !self.announced.contains(key))
                .map(|(_, call)| call),
        );
        pieces
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(method: &str, thread: &str, item: Value) -> ServerEvent {
        ServerEvent {
            method: method.to_owned(),
            params: json!({"threadId":thread,"turnId":"turn","item":item}),
        }
    }

    fn raw(thread: &str, item: Value) -> ServerEvent {
        event("rawResponseItem/completed", thread, item)
    }

    fn call(id: &str) -> Value {
        json!({"type":"function_call","name":"exec_command","call_id":id,"arguments":"{}"})
    }

    fn answer(id: &str, output: &str) -> Value {
        json!({"type":"function_call_output","call_id":id,"output":output})
    }

    fn command(id: &str, status: &str) -> Value {
        json!({"type":"commandExecution","id":id,"status":status})
    }

    /// The piece `event` says is over.
    fn over(work: &mut Work, event: &ServerEvent) -> Option<Piece> {
        match work.note(event)? {
            Told::Over(piece) => Some(piece),
            Told::Began(_) => None,
        }
    }

    #[test]
    fn a_call_is_given_back_once_answered_where_no_item_showed_it() {
        let mut work = Work::default();
        assert_eq!(work.note(&raw("one", call("a"))), None);
        assert_eq!(work.note(&raw("one", call("b"))), None);
        let started = event("item/started", "one", command("a", "inProgress"));
        let Some(Told::Began(begun)) = work.note(&started) else {
            panic!("it has begun");
        };
        assert_eq!(begun.item, command("a", "inProgress"));
        // Said again as it goes on, it has begun once.
        let updated = event("item/updated", "one", command("a", "inProgress"));
        assert_eq!(work.note(&updated), None);
        let completed = event("item/completed", "one", command("a", "completed"));
        let finished = over(&mut work, &completed);
        assert_eq!(finished.unwrap().summary(), "commandExecution");
        assert_eq!(work.note(&raw("one", answer("a", "done"))), None);
        let stopped = over(&mut work, &raw("one", answer("b", "denied"))).unwrap();
        assert_eq!(stopped.summary(), "exec_command");
        assert_eq!(stopped.item["output"], "denied");

        // Another thread's call of the same id is another call.
        assert_eq!(work.note(&raw("two", call("a"))), None);
        assert!(work.note(&raw("two", answer("a", "denied"))).is_some());
        // Words of the model's are no call.
        let words = json!({"type":"message","id":"m","content":[]});
        assert_eq!(work.note(&raw("one", words)), None);
        assert_eq!(work.take_unfinished(), []);
    }

    #[test]
    fn what_has_not_finished_is_taken_once() {
        let mut work = Work::default();
        // Left running, its model told so.
        work.note(&raw("one", call("server")));
        work.note(&event(
            "item/started",
            "one",
            command("server", "inProgress"),
        ));
        assert_eq!(work.note(&raw("one", answer("server", "running"))), None);
        // Started and not answered yet.
        work.note(&raw("one", call("build")));
        work.note(&event(
            "item/started",
            "one",
            command("build", "inProgress"),
        ));
        // Called and not started yet.
        work.note(&raw("one", call("next")));

        let left = work.take_unfinished();
        let left: Vec<_> = left
            .iter()
            .map(|piece| (piece.summary(), piece.item["output"].as_str()))
            .collect();
        assert_eq!(
            left,
            [
                ("commandExecution", None),
                ("commandExecution", Some("running")),
                ("exec_command", None),
            ]
        );
        assert_eq!(work.take_unfinished(), []);
    }

    #[test]
    fn work_with_nothing_heard_of_the_model_went_unheard() {
        let mut work = Work::default();
        assert!(!work.went_unheard());
        work.note(&event("item/completed", "one", command("a", "completed")));
        assert!(work.went_unheard());
        assert!(!work.went_unheard(), "it is said once");
        work.note(&raw("one", call("a")));
        assert!(!work.went_unheard());
    }
}
