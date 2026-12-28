//! What a person knows a run by, and what a run is asking them, each in a
//! line: for the lists that show runs and their workers, and for the
//! messages that tell of a run.

use std::collections::HashMap;

use serde_json::Value;
use swage_core::{
    StorageError,
    secret_masking::{mask_answer, mask_record_text},
};
use swage_protocol::client::conversation::SessionWorkflowWorker;
use swage_storage::{OpenWorkflowQuestion, WorkflowRunRecord};
use uuid::Uuid;

use crate::state::AppState;

/// The most of a run's input a line shows: enough to tell two runs apart.
const RUN_GIVEN_CHARS: usize = 200;

/// The most of a run's question a line shows. The run's page has the rest.
const QUESTION_CHARS: usize = 300;

/// What a run is known by.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RunName {
    pub(crate) name: String,
    /// What the run was started with. Absent where it was started with
    /// nothing.
    pub(crate) given: Option<String>,
}

impl RunName {
    pub(crate) fn of(state: &AppState, run: &WorkflowRunRecord) -> Self {
        Self {
            name: run
                .script_name
                .clone()
                .unwrap_or_else(|| "Inline workflow".into()),
            given: in_a_line(state, &run.args, RUN_GIVEN_CHARS),
        }
    }
}

/// The run's name, and what it was given where it was given anything.
impl std::fmt::Display for RunName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.given {
            Some(given) => write!(f, "{}: {given}", self.name),
            None => f.write_str(&self.name),
        }
    }
}

/// A run's question in a line, or nothing where its script gave no words
/// to it.
pub(crate) fn question_line(state: &AppState, question: &OpenWorkflowQuestion) -> Option<String> {
    in_a_line(state, &question.content, QUESTION_CHARS)
}

/// A script's value as a person would say it in a line: a lone value by
/// itself, several each after its name, and one with parts of its own as
/// JSON.
fn in_a_line(state: &AppState, value: &Value, most: usize) -> Option<String> {
    fn plain(value: &Value) -> Option<String> {
        let text = match value {
            Value::Null => return None,
            Value::Object(fields) if fields.is_empty() => return None,
            Value::String(text) => text.split_whitespace().collect::<Vec<_>>().join(" "),
            Value::Array(items)
                if !items
                    .iter()
                    .any(|item| item.is_null() || item.is_array() || item.is_object()) =>
            {
                items
                    .iter()
                    .filter_map(plain)
                    .collect::<Vec<_>>()
                    .join(", ")
            }
            value => value.to_string(),
        };
        (!text.is_empty()).then_some(text)
    }

    // A stored secret is recognised only as it was stored, so it is masked
    // in the value, before that is laid out in a line.
    let secrets = state.storage.registered_secret_values().current();
    let mut value = value.clone();
    mask_answer(&mut value, &secrets, &Default::default());
    let mut line = match &value {
        Value::Object(fields) => {
            let named: Vec<(&String, String)> = fields
                .iter()
                .filter_map(|(name, value)| Some((name, plain(value)?)))
                .collect();
            match &named[..] {
                [] => return None,
                [(_, only)] => only.clone(),
                several => several
                    .iter()
                    .map(|(name, value)| format!("{name}: {value}"))
                    .collect::<Vec<_>>()
                    .join(" · "),
            }
        }
        value => plain(value)?,
    };
    // One the layout itself brought together, before the line is cut within it.
    mask_record_text(&mut line, &secrets);
    if let Some((end, _)) = line.char_indices().nth(most) {
        line.truncate(end);
        line.push('…');
    }
    Some(line)
}

/// A run some listed session works for.
struct WorkedRun {
    name: RunName,
    /// What the run calls each piece of work, by the turn that does it.
    labels: HashMap<Uuid, String>,
}

/// What a list of sessions calls each one's agent and the run it works for,
/// each read once for the whole list.
pub(crate) struct ListedNames<'a> {
    state: &'a AppState,
    agents: HashMap<(String, Uuid), String>,
    runs: HashMap<Uuid, Option<WorkedRun>>,
}

impl<'a> ListedNames<'a> {
    pub(crate) fn new(state: &'a AppState) -> Self {
        Self {
            state,
            agents: HashMap::new(),
            runs: HashMap::new(),
        }
    }

    /// What `agent_id` is called in the scope the session runs under.
    pub(crate) async fn agent(
        &mut self,
        agent_id: &str,
        topic_id: Uuid,
    ) -> Result<String, swage_core::GatewayError> {
        let key = (agent_id.to_owned(), topic_id);
        if let Some(name) = self.agents.get(&key) {
            return Ok(name.clone());
        }
        let name =
            super::session_agent_display_name(self.state.storage.as_ref(), agent_id, topic_id)
                .await?;
        self.agents.insert(key, name.clone());
        Ok(name)
    }

    /// The run a worker's session works for, and what the run calls the work
    /// of `turn`. `None` where the run is no longer stored.
    pub(crate) async fn worker(
        &mut self,
        run_id: Uuid,
        turn: Option<Uuid>,
    ) -> Result<Option<SessionWorkflowWorker>, StorageError> {
        let storage = &self.state.storage;
        if !self.runs.contains_key(&run_id) {
            let worked = match storage.get_workflow_run(run_id).await? {
                Some(run) => Some(WorkedRun {
                    name: RunName::of(self.state, &run),
                    labels: storage
                        .workflow_call_labels(run_id)
                        .await?
                        .into_iter()
                        .collect(),
                }),
                None => None,
            };
            self.runs.insert(run_id, worked);
        }
        Ok(self.runs[&run_id]
            .as_ref()
            .map(|run| SessionWorkflowWorker {
                run_id,
                run_name: run.name.name.clone(),
                run_given: run.name.given.clone(),
                label: turn.and_then(|turn| run.labels.get(&turn)).cloned(),
            }))
    }
}
