//! The curator slot's body served by a plugin: the plugin is handed the
//! pass's brief as a `CuratorInput`, has the host run the pass's one turn
//! (`swage.runTurn`), and answers with a `CuratorOutput` read off that turn.
//! What runs the turn is the curation pass's own ([`PassTurn`]); this module
//! holds the plugin to one turn per invocation and says whether the turn
//! started, which decides whether a failure may still fall back to the
//! built-in curator.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use swage_plugin::{HostCallFailure, PluginHost};
use swage_protocol::client::turn_graph::{StepFiller, TurnSlot};
use swage_protocol::plugin::isolate::{
    CuratorInput, CuratorOutput, PluginTurnReply, PluginTurnRequest,
};
use uuid::Uuid;

use super::slot::PluginSlot;
use crate::state::AppState;

/// Runs the one turn a curation pass is: the pass's recorded turn, in its
/// curator session, as the curator's definition.
#[async_trait]
pub(crate) trait PassTurn: Send + Sync {
    /// Run the turn. A second request, once the turn has started, is refused.
    async fn run(&self, request: PluginTurnRequest) -> Result<PluginTurnReply, HostCallFailure>;
    /// Whether the turn has started, so that nothing may run it again.
    fn started(&self) -> bool;
}

/// How a plugin's curation ended.
pub(crate) enum PluginCuration {
    /// The plugin answered after its turn ran.
    Answered(CuratorOutput),
    /// The turn ran and the plugin then failed, or answered in a shape the
    /// slot does not take: the pass fails, and nothing reruns the turn.
    FailedAfterTurn(String),
    /// The plugin ended without the turn starting: the built-in curator may
    /// still run it, for this reason.
    NoTurn(String),
}

/// The host a curator slot's body runs under: the slot's own, which also
/// runs the pass's turn.
struct CuratorHost {
    inner: Arc<dyn PluginHost>,
    turn: Arc<dyn PassTurn>,
}

#[async_trait]
impl PluginHost for CuratorHost {
    async fn call_tool(&self, name: &str, arguments: Value) -> Result<Value, HostCallFailure> {
        self.inner.call_tool(name, arguments).await
    }

    async fn complete(&self, request: Value) -> Result<Value, HostCallFailure> {
        self.inner.complete(request).await
    }

    async fn context(&self, request: Value) -> Result<Value, HostCallFailure> {
        self.inner.context(request).await
    }

    async fn run_turn(
        &self,
        request: PluginTurnRequest,
    ) -> Result<PluginTurnReply, HostCallFailure> {
        self.turn.run(request).await
    }

    async fn read_secret(&self, name: &str) -> Result<String, HostCallFailure> {
        self.inner.read_secret(name).await
    }

    fn log(&self, message: &str) {
        self.inner.log(message);
    }

    fn invocation_stop(&self) -> Option<tokio_util::sync::CancellationToken> {
        self.inner.invocation_stop()
    }
}

impl PluginSlot {
    /// The curator slot's body over `input`, its turn run by `turn`.
    pub(crate) async fn curate(
        &self,
        input: &CuratorInput,
        turn: Arc<dyn PassTurn>,
    ) -> PluginCuration {
        let function = TurnSlot::Curator.as_str();
        let inner = match self.invocation_host("slot", function) {
            Ok(host) => host,
            Err(error) => return PluginCuration::NoTurn(format!("{}: {error}", self.plugin)),
        };
        let host = Arc::new(CuratorHost {
            inner,
            turn: Arc::clone(&turn),
        });
        let input = serde_json::to_value(input).expect("a curator input serialises");
        let answer = self
            .runtime
            .invoke_slot(function, &input, &self.context, host)
            .await;
        let answered = answer
            .map_err(|error| {
                self.note_failure(function, &error);
                format!("{}: {error}", self.plugin)
            })
            .and_then(|value| {
                serde_json::from_value::<CuratorOutput>(value).map_err(|error| {
                    format!(
                        "{}: the curator slot's answer is not a curation pass: {error}",
                        self.plugin
                    )
                })
            });
        match (answered, turn.started()) {
            (Ok(output), true) => PluginCuration::Answered(output),
            (Err(reason), true) => PluginCuration::FailedAfterTurn(reason),
            (Ok(_), false) => PluginCuration::NoTurn(format!(
                "{}: the curator slot answered without running the pass's turn",
                self.plugin
            )),
            (Err(reason), false) => PluginCuration::NoTurn(reason),
        }
    }
}

/// Why a turn `plugin` asks for would call back into it, when it would: an
/// isolate serves one call at a time, so a hook or step of the same plugin
/// on the turn's path would wait on the handler waiting for the turn. The
/// curator slot itself is the caller, so it is not counted. A provider
/// adapter is drawn round by round, so it is not counted here: the turn is
/// marked as one the plugin awaits, and its own adapter refuses the turn's
/// rounds.
pub(crate) async fn turn_would_reenter(
    state: &AppState,
    plugin: &str,
    topic_id: Uuid,
) -> Option<String> {
    let graph = state.turn_graph.served(Some(topic_id)).await;
    let candidate = |named: &str, location: Option<String>| {
        named == plugin
            || location.is_some_and(|location| {
                state
                    .plugins
                    .variants_of(&location, Some(topic_id))
                    .iter()
                    .any(|name| name == plugin)
            })
    };
    let step = graph.graph.steps.iter().find(|step| {
        step.slot != TurnSlot::Curator
            && match &step.filler {
                StepFiller::Plugin { name } => {
                    candidate(name, Some(format!("slot.{}", step.function_name())))
                }
                _ => false,
            }
    });
    if let Some(step) = step {
        return Some(format!(
            "plugin '{plugin}' also fills the step '{}' its turn would run",
            step.id
        ));
    }
    graph
        .graph
        .hooks
        .iter()
        .find(|hook| candidate(&hook.plugin, hook.variant_location()))
        .map(|hook| {
            format!(
                "plugin '{plugin}' also serves the {} hook its turn would run",
                hook.point.as_str()
            )
        })
}
