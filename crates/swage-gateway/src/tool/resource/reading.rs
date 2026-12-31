//! An agent's view of a successful route answer. Operation ids are unique
//! across resources (see the catalogue). Register a reading here and keep
//! its implementation beside its resource. See `reading/example.rs`.

use async_trait::async_trait;
use axum::http::Extensions;
use serde_json::Value;
use swage_core::ToolError;
use swage_protocol::client::routes::Route;
use swage_tool::context::ToolContext;

use super::{Call, reads};
use crate::config_change::AgentCaller;

mod transcript;
mod wording;

pub(super) const READINGS: &[Reading] = &[
    Reading {
        operation: "get_thread",
        summary: Some(
            "Read one thread of a conversation, by its `thread_id` as `path.id`. With no \
             `view` the answer is a short first read, which says what it leaves out. `view` \
             finds text and opens one message, one call's result or one summarised stretch.",
        ),
        present: Presentation::Read(&transcript::Thread),
    },
    Reading {
        operation: "get_conversation",
        summary: Some(
            "Read the thread a conversation began on, by the conversation's id as `path.id`. \
             With no `view` the answer is a short first read, which says what it leaves out, \
             and `view` reads further, as for `get_thread`.",
        ),
        present: Presentation::Read(&transcript::Thread),
    },
    Reading {
        operation: "abandon_thread",
        summary: None,
        present: Presentation::Change(&transcript::Thread),
    },
    Reading {
        operation: "search_conversations",
        summary: Some(
            "Find `query.text` (required; one exact phrase, ignoring case) in what people, \
             agents and tools said in every conversation, archived ones and branches \
             included, but not in what an earlier search or reading of a conversation \
             returned. Each match's `open` is the call that reads its conversation there.",
        ),
        present: Presentation::Read(&transcript::Search),
    },
    Reading {
        operation: "get_turn",
        summary: None,
        present: Presentation::Read(&transcript::Turn),
    },
];

pub(super) struct Reading {
    pub operation: &'static str,
    pub summary: Option<&'static str>,
    pub present: Presentation,
}

#[derive(Clone, Copy)]
pub(super) enum Presentation {
    Read(&'static dyn View),
    Change(&'static dyn Receipt),
}

/// A view is an optional object of tool arguments, separate from the
/// request. Its fields are described once for the whole tool, so a name
/// means the same in every view of a resource. Supply a self-contained
/// object schema with inline properties. Omission means the default reading.
#[async_trait]
pub(super) trait View: Sync {
    fn schema(&self) -> Value;
    /// Whether the view selects what to read, in place of the route's own
    /// query, which is then not among the operation's arguments.
    fn replaces_query(&self) -> bool {
        false
    }
    async fn read(
        &self,
        answer: Answer<'_>,
        call: &Call,
        view: Option<&Value>,
    ) -> Result<Value, ToolError>;
}

/// The change has succeeded. Its receipt cannot reject it or take a
/// continuation. Derive the next read from the returned item, without
/// passing on the request that made the change.
#[async_trait]
pub(super) trait Receipt: Sync {
    async fn changed(&self, answer: Answer<'_>) -> Value;
}

/// A handler can attach typed provenance to its response extensions without
/// putting it on the wire. Extensions are for origin and identity only.
/// All content comes from the masked value.
pub(super) struct Answer<'a> {
    pub value: Value,
    pub provenance: Extensions,
    pub caller: &'a AgentCaller,
    pub context: &'a dyn ToolContext,
}

/// The same binding supplies discovery, explanation and execution.
#[derive(Clone)]
pub(super) struct Operation {
    pub route: Route,
    pub reading: Option<&'static Reading>,
}

impl Operation {
    pub fn new(mut route: Route, readings: &'static [Reading]) -> Self {
        let reading = readings.iter().find(|r| r.operation == route.operation_id);
        if let Some(r) = reading {
            assert_eq!(
                reads(&route),
                matches!(r.present, Presentation::Read(_)),
                "wrong reading for {}",
                r.operation
            );
            if matches!(r.present, Presentation::Read(view) if view.replaces_query()) {
                route.query_parameters.clear();
            }
        }
        Self { route, reading }
    }

    pub fn summary(&self) -> &'static str {
        self.reading
            .and_then(|reading| reading.summary)
            .unwrap_or(self.route.summary)
    }

    pub fn view(&self) -> Option<Value> {
        match self.reading?.present {
            Presentation::Read(view) => Some(view.schema()),
            Presentation::Change(_) => None,
        }
    }
}

#[cfg(test)]
mod example;
