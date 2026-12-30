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

pub(super) const READINGS: &[Reading] = &[];

pub(super) struct Reading {
    pub operation: &'static str,
    pub summary: &'static str,
    pub present: Presentation,
}

#[derive(Clone, Copy)]
pub(super) enum Presentation {
    Read(&'static dyn View),
    Change(&'static dyn Receipt),
}

/// A view is an optional object of tool arguments, separate from the
/// request. Supply a self-contained object schema with inline properties.
/// Omission means the default reading.
#[async_trait]
pub(super) trait View: Sync {
    fn schema(&self) -> Value;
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
    pub fn new(route: Route, readings: &'static [Reading]) -> Self {
        let reading = readings.iter().find(|r| r.operation == route.operation_id);
        if let Some(r) = reading {
            assert_eq!(
                reads(&route),
                matches!(r.present, Presentation::Read(_)),
                "wrong reading for {}",
                r.operation
            );
        }
        Self { route, reading }
    }

    pub fn summary(&self) -> &'static str {
        self.reading
            .map_or(self.route.summary, |reading| reading.summary)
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
