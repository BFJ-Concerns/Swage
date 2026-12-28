//! What Codex tells of its model calls, the turn's own and those of the
//! agents it started for the turn.
//!
//! Codex counts a thread's tokens as each call ends, and names the model an
//! agent was given on the thread that started it.

use std::collections::{HashMap, HashSet};

use serde_json::Value;
use swage_codex::ServerEvent;

use super::super::program::{CallUsage, count};
use super::turns::{CodexTurns, turn_id};

/// One finished model call of one of the turns doing this turn's work.
#[derive(Debug, PartialEq)]
pub(super) struct Call {
    /// What it took, or none where Codex did not say.
    pub(super) usage: Option<CallUsage>,
    pub(super) by: By,
}

#[derive(Debug, PartialEq)]
pub(super) enum By {
    /// A turn Codex was asked for.
    Reply,
    /// An agent Codex started, on this model where Codex has named it.
    Agent { model: Option<String> },
}

/// What is known of a thread's calls so far.
enum Counted {
    /// What Codex last said that the thread has taken in all, and with its
    /// last call.
    At(Value, Value),
    /// That there were some, for a turn before this one.
    Before,
}

pub(super) struct ModelCalls {
    /// By thread. An agent's is not here until it is counted.
    counted: HashMap<String, Counted>,
    /// The model each agent was given, by its thread.
    given: HashMap<String, String>,
    /// The model Codex has moved an agent's turn to, by the turn.
    moved: HashMap<String, String>,
    /// The turns Codex has told a call of.
    told: HashSet<String>,
}

impl ModelCalls {
    /// For a turn that works on `thread_id`, which it either `starts` or goes
    /// on with.
    pub(super) fn on(thread_id: &str, starts: bool) -> Self {
        let counted = if starts {
            Counted::At(Value::Null, Value::Null)
        } else {
            Counted::Before
        };
        Self {
            counted: HashMap::from([(thread_id.to_owned(), counted)]),
            given: HashMap::new(),
            moved: HashMap::new(),
            told: HashSet::new(),
        }
    }

    /// Take in what Codex said, and give the call it tells of, where one of
    /// `turns` made it. A turn that ended with its work done made a call even
    /// where Codex counted none. `since_stop` is whether Codex was being
    /// asked to stop by then. Asked once of each notification, in order.
    pub(super) fn note(
        &mut self,
        notification: &ServerEvent,
        turns: &CodexTurns,
        since_stop: bool,
    ) -> Option<Call> {
        let params = &notification.params;
        let method = notification.method.as_str();
        // What the thread has taken moves on whichever turn it was for.
        let counts =
            method == "thread/tokenUsage/updated" && !self.counts_again(params, since_stop);
        if !turns.include(params) {
            return None;
        }
        let turn = turn_id(params)?;
        match method {
            // The model a call to start an agent asks for is no answer: the
            // agent can be given another.
            "item/started" | "item/completed" => {
                let item = &params["item"];
                if item["type"] == "subAgentActivity"
                    && let Some(agent) = item["agentThreadId"].as_str()
                    && let Some(model) = item["model"].as_str()
                {
                    self.given.insert(agent.to_owned(), model.to_owned());
                }
                return None;
            }
            "model/rerouted" => {
                if let Some(model) = params["toModel"].as_str() {
                    self.moved.insert(turn.to_owned(), model.to_owned());
                }
                return None;
            }
            "thread/tokenUsage/updated" if counts => {}
            "turn/completed"
                if params.pointer("/turn/status") == Some(&"completed".into())
                    && !self.told.contains(turn) => {}
            _ => return None,
        }
        self.told.insert(turn.to_owned());
        Some(Call {
            usage: last_call(params).and_then(call_usage),
            by: if turns.is_an_agent_s(params) {
                let given = || self.given.get(params["threadId"].as_str()?);
                By::Agent {
                    model: self.moved.get(turn).or_else(given).cloned(),
                }
            } else {
                By::Reply
            },
        })
    }

    /// Whether `params` only counts a thread's last call again, which Codex
    /// does as it interrupts a turn, and under that turn's name where the
    /// call was an earlier one's. Neither that call nor the thread's total
    /// moves then. Where the count before is not known, one given while Codex
    /// is being stopped is taken for such: a turn's own call is over for
    /// Codex then only by finishing. An agent's is new all the same where it
    /// is of its thread's first call.
    fn counts_again(&mut self, params: &Value, since_stop: bool) -> bool {
        let (Some(thread), Some(total)) = (
            params["threadId"].as_str(),
            params.pointer("/tokenUsage/total"),
        ) else {
            return false;
        };
        let last = last_call(params).unwrap_or(&Value::Null);
        let now = Counted::At(total.clone(), last.clone());
        match self.counted.insert(thread.to_owned(), now) {
            Some(Counted::At(total_before, last_before)) => {
                total_before == *total && last_before == *last
            }
            Some(Counted::Before) => since_stop,
            None => since_stop && total != last,
        }
    }
}

/// What Codex says the last model call on a thread took.
fn last_call(params: &Value) -> Option<&Value> {
    params
        .pointer("/tokenUsage/last")
        .or_else(|| params.get("last"))
}

/// Codex counts what the cache held as part of the prompt.
fn call_usage(usage: &Value) -> Option<CallUsage> {
    Some(CallUsage {
        input: count(usage, "inputTokens")?,
        output: count(usage, "outputTokens")?,
        cache_read: count(usage, "cachedInputTokens"),
        cache_write: count(usage, "cacheWriteInputTokens"),
        // It says nothing of how long a write is kept.
        cache_write_long: None,
    })
}
