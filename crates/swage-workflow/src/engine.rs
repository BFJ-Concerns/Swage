mod metadata;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use swage_isolate::{
    HostCalls, IsolateError, IsolateLimits, Program, Termination, on_engine_thread,
};
use thiserror::Error;
use tokio_util::sync::CancellationToken;

use crate::host_calls::WorkflowHostCalls;
use crate::{ModelRole, RoleModels, WorkflowHost};

pub(crate) fn named_host_error(error: &str, fallback: &str) -> (String, String) {
    const NAMES: [(&str, &str); 20] = [
        ("AgentCallError", "AgentCallError"),
        ("EffortFloorError", "EffortFloorError"),
        ("AgentCallTimeoutError", "AgentCallTimeoutError"),
        ("BudgetExceededError", "BudgetExceededError"),
        ("BudgetWindDownError", "BudgetWindDownError"),
        ("DeliveryNotGrantedError", "DeliveryNotGrantedError"),
        ("WorkflowCancelledError", "WorkflowCancelledError"),
        ("NondeterministicReplayError", "NondeterministicCallError"),
        ("WorkerPlacementError", "WorkerPlacementError"),
        ("EmptyAgentOutputError", "EmptyAgentOutputError"),
        ("WorkflowCompositionError", "WorkflowCompositionError"),
        ("WaitTimerError", "WaitTimerError"),
        ("RunEventError", "RunEventError"),
        ("BudgetSnapshotError", "BudgetSnapshotError"),
        ("InvalidAgentOptionError", "InvalidAgentOptionError"),
        ("InvalidAgentPromptError", "InvalidAgentPromptError"),
        ("InvalidAgentSchemaError", "InvalidAgentSchemaError"),
        ("WorkflowReferenceError", "WorkflowReferenceError"),
        ("WorkflowArgumentsError", "WorkflowArgumentsError"),
        ("KnowledgeStoreError", "KnowledgeStoreError"),
    ];
    NAMES
        .iter()
        .find_map(|(prefix, public_name)| {
            error.strip_prefix(prefix).map(|message| {
                (
                    (*public_name).to_string(),
                    message.trim_start_matches([':', ' ']).to_string(),
                )
            })
        })
        .unwrap_or_else(|| (fallback.to_string(), error.to_string()))
}

pub(crate) fn is_pre_spawn_author_error(error: &str) -> bool {
    [
        "InvalidAgentOptionError",
        "InvalidAgentPromptError",
        "InvalidAgentSchemaError",
        "WorkflowReferenceError",
        "WorkflowArgumentsError",
    ]
    .iter()
    .any(|prefix| error.starts_with(prefix))
}

/// Hard limits applied by the host to each fresh JavaScript isolate.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EngineLimits {
    pub memory_bytes: usize,
    /// The longest a script may execute without yielding to the host: a
    /// script awaiting an agent is not executing, a loop that never awaits is.
    pub continuous_execution: Duration,
}

impl EngineLimits {
    const fn isolate(self) -> IsolateLimits {
        IsolateLimits {
            heap_bytes: self.memory_bytes,
            continuous_execution: self.continuous_execution,
        }
    }
}

/// What the host grants this script instance. Capability comes from the host,
/// never from script content: `deliver` exists only under a delivery grant,
/// and `workflow()` only at the top level — a child run's engine is built
/// with `composition: false`, which is what bounds nesting to one level.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ScriptCapabilities {
    pub delivery: bool,
    pub composition: bool,
    pub captured_sources: bool,
}

/// Portable declarations the host reads from a workflow before execution.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScriptMeta {
    pub name: Option<String>,
    pub description: Option<String>,
    /// Opaque identity used to group records of runs of the same task.
    /// Header metadata stays outside the caged runtime.
    pub task: Option<String>,
    /// Optional JSON Schema governing the value passed as this workflow's
    /// arguments. Header metadata stays outside the caged runtime.
    pub argument_schema: Option<Value>,
    /// Model choices keyed by the role name used in `workerModel(role)` and
    /// `workerFamily(role)`.
    pub model_roles: BTreeMap<String, ModelRole>,
}

/// Read an optional leading portable `export const meta = { … };` header.
/// Each top-level key is a double-quoted JSON string or matches
/// `[A-Za-z_$][A-Za-z0-9_$]*`. Comments may surround members and their
/// colons. Unsupported or repeated keys are errors even on unknown fields.
pub fn script_meta(source: &str) -> Result<ScriptMeta, String> {
    let Some((object, _)) = split_meta_header(source)? else {
        return Ok(ScriptMeta::default());
    };
    let fields = metadata::Fields::parse(object)?;
    Ok(ScriptMeta {
        name: fields.string("name"),
        description: fields.string("description"),
        task: fields.string("task"),
        argument_schema: fields.json("argumentSchema")?,
        model_roles: fields.json("modelRoles")?.unwrap_or_default(),
    })
}

/// Return a leading portable `meta` object and the source following it.
fn split_meta_header(source: &str) -> Result<Option<(&str, &str)>, String> {
    let rest = &source[skip_whitespace_and_comments(source)..];
    let Some(after_export) = rest.strip_prefix("export") else {
        return Ok(None);
    };
    let Some(after_const) = after_export.trim_start().strip_prefix("const") else {
        return Ok(None);
    };
    let Some(after_meta) = after_const.trim_start().strip_prefix("meta") else {
        return Ok(None);
    };
    let after_equals = after_meta
        .trim_start()
        .strip_prefix('=')
        .ok_or("workflow meta must be assigned an object literal")?;
    let object = after_equals.trim_start();
    if !object.starts_with('{') {
        return Err("workflow meta must be an object literal".into());
    }
    let end = find_balanced_object_end(object)?;
    let mut body = object[end + 1..].trim_start();
    if let Some(after_semicolon) = body.strip_prefix(';') {
        body = after_semicolon;
    }
    Ok(Some((&object[..=end], body)))
}

/// Splits optional portable `meta` and `defaults` headers off a script
/// body. The body is wrapped in an async function before evaluation, where
/// `export` is a syntax error — so the header can only be the first
/// statement (comments permitted before it), and an existing script cannot
/// already contain one.
fn extract_defaults(source: &str) -> Result<(Option<String>, &str), String> {
    let body = split_meta_header(source)?.map_or(source, |(_, body)| body);
    let header_end = skip_whitespace_and_comments(body);
    let rest = &body[header_end..];
    let Some(after_keyword) = rest.strip_prefix("export") else {
        return Ok((None, body));
    };
    let after_keyword = after_keyword.trim_start();
    let Some(after_const) = after_keyword.strip_prefix("const") else {
        return Err("workflow `export` may only introduce `const defaults`".into());
    };
    let after_const = after_const.trim_start();
    let Some(after_name) = after_const.strip_prefix("defaults") else {
        return Err("workflow `export const` may only declare `defaults`".into());
    };
    let after_name = after_name.trim_start();
    let Some(after_equals) = after_name.strip_prefix('=') else {
        return Err("workflow defaults must be assigned an object literal".into());
    };
    let object = after_equals.trim_start();
    if !object.starts_with('{') {
        return Err("workflow defaults must be an object literal".into());
    }
    let end = find_balanced_object_end(object)?;
    let literal = &object[..=end];
    let mut body = object[end + 1..].trim_start();
    if let Some(after_semicolon) = body.strip_prefix(';') {
        body = after_semicolon;
    }
    Ok((Some(literal.to_string()), body))
}

/// Byte offset of the first token past leading whitespace and `//`/`/* */`
/// comments — where a `defaults` header may legitimately start.
fn skip_whitespace_and_comments(source: &str) -> usize {
    let bytes = source.as_bytes();
    let mut index = 0usize;
    loop {
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if bytes[index..].starts_with(b"//") {
            while index < bytes.len() && bytes[index] != b'\n' {
                index += 1;
            }
            continue;
        }
        if bytes[index..].starts_with(b"/*") {
            match source[index + 2..].find("*/") {
                Some(end) => {
                    index += 2 + end + 2;
                    continue;
                }
                None => return index,
            }
        }
        return index;
    }
}

/// Finds the closing brace of an object literal starting at byte 0, skipping
/// strings, template literals, and comments so their braces do not count.
fn find_balanced_object_end(source: &str) -> Result<usize, String> {
    let bytes = source.as_bytes();
    let mut depth = 0usize;
    let mut index = 0usize;
    while index < bytes.len() {
        match bytes[index] {
            b'{' | b'[' | b'(' => depth += 1,
            b'}' | b']' | b')' => {
                depth -= 1;
                if depth == 0 {
                    if bytes[index] != b'}' {
                        return Err(
                            "workflow defaults object closed with the wrong delimiter".into()
                        );
                    }
                    return Ok(index);
                }
            }
            quote @ (b'"' | b'\'' | b'`') => {
                index += 1;
                while index < bytes.len() {
                    if bytes[index] == b'\\' {
                        index += 1;
                    } else if bytes[index] == quote {
                        break;
                    }
                    index += 1;
                }
                if index >= bytes.len() {
                    return Err("workflow defaults string is not terminated".into());
                }
            }
            b'/' if bytes.get(index + 1) == Some(&b'/') => {
                while index < bytes.len() && bytes[index] != b'\n' {
                    index += 1;
                }
                continue;
            }
            b'/' if bytes.get(index + 1) == Some(&b'*') => match source[index + 2..].find("*/") {
                Some(end) => index += 2 + end + 1,
                None => return Err("workflow defaults comment is not terminated".into()),
            },
            _ => {}
        }
        index += 1;
    }
    Err("workflow defaults object is not balanced".into())
}

impl Default for EngineLimits {
    fn default() -> Self {
        Self {
            memory_bytes: 64 * 1024 * 1024,
            continuous_execution: Duration::from_secs(30),
        }
    }
}

#[derive(Debug, Error)]
pub enum WorkflowEngineError {
    /// The engine refused or could not complete the program for a reason
    /// that is neither the script's exception nor a limit: a result that is
    /// not a string, a program that drained with its promise still pending,
    /// or a runtime that could not be built.
    #[error("JavaScript engine error: {0}")]
    Runtime(String),

    #[error("workflow execution was cancelled")]
    Cancelled,

    /// The isolate ended the script for crossing a limit; the reason is
    /// recorded by the caller.
    #[error("workflow execution was terminated: {0}")]
    Terminated(Termination),

    #[error("workflow script failed: {0}")]
    Script(String),

    #[error("workflow script failed: {message}")]
    AgentCall {
        host_reference: String,
        message: String,
        stack: Option<String>,
    },
}

/// Creates one isolated JavaScript runtime per workflow attempt.
pub struct WorkflowEngine {
    limits: EngineLimits,
}

/// Parse a workflow through the same header extraction and async-function body
/// grammar that execution uses, without evaluating the defaults or body.
pub fn parse_workflow(source: &str) -> Result<(), String> {
    let (defaults, source) = extract_defaults(source)?;
    on_engine_thread(|| {
        let mut program = Program::new(EngineLimits::default().isolate(), None, None)?;
        if let Some(defaults) = defaults {
            let assignment = format!("globalThis.__defaults = {defaults};");
            let assignment =
                serde_json::to_string(&assignment).expect("workflow defaults serialise");
            program.execute(
                "swage:workflow-parse-defaults",
                format!("Function({assignment});"),
            )?;
        }
        let source = serde_json::to_string(source).expect("workflow source serialises");
        program
            .execute(
                "swage:workflow-parse",
                format!("Object.getPrototypeOf(async function() {{}}).constructor({source});"),
            )
            .map(drop)
    })
    .and_then(|parsed| parsed)
    .map_err(|error| error.to_string())
}

impl WorkflowEngineError {
    /// What a script's own exception said — the first line of the error it
    /// threw — read back from `recorded`, the text a run keeps for its
    /// failure (this error's `Display`). `None` where the failure was not the
    /// script's own exception.
    pub fn thrown_by_script(recorded: &str) -> Option<&str> {
        let thrown = recorded.strip_prefix(SCRIPT_FAILURE)?;
        thrown.lines().next().filter(|line| !line.trim().is_empty())
    }
}

/// How [`WorkflowEngineError::Script`] opens when displayed.
const SCRIPT_FAILURE: &str = "workflow script failed: ";

impl From<IsolateError> for WorkflowEngineError {
    fn from(error: IsolateError) -> Self {
        match error {
            IsolateError::Terminated(Termination::Cancelled) => Self::Cancelled,
            IsolateError::Terminated(reason) => Self::Terminated(reason),
            IsolateError::Script(exception) => Self::Script(exception.to_string()),
            IsolateError::Engine(message) => Self::Runtime(message),
        }
    }
}

impl WorkflowEngine {
    pub const fn new(limits: EngineLimits) -> Self {
        Self { limits }
    }

    pub async fn execute(
        &self,
        source: &str,
        cancellation: CancellationToken,
    ) -> Result<String, WorkflowEngineError> {
        self.execute_hosted(
            source,
            "null",
            cancellation,
            None,
            ScriptCapabilities::default(),
        )
        .await
    }

    pub async fn execute_hosted(
        &self,
        source: &str,
        args_json: &str,
        cancellation: CancellationToken,
        host: Option<Arc<dyn WorkflowHost>>,
        capabilities: ScriptCapabilities,
    ) -> Result<String, WorkflowEngineError> {
        self.execute_with_models(
            source,
            args_json,
            cancellation,
            host,
            capabilities,
            &RoleModels::default(),
        )
        .await
    }

    pub async fn execute_with_models(
        &self,
        source: &str,
        args_json: &str,
        cancellation: CancellationToken,
        host: Option<Arc<dyn WorkflowHost>>,
        capabilities: ScriptCapabilities,
        models: &RoleModels,
    ) -> Result<String, WorkflowEngineError> {
        let (defaults_json, source) =
            extract_defaults(source).map_err(WorkflowEngineError::Script)?;
        let host_calls = host.map(|host| {
            Arc::new(WorkflowHostCalls::new(
                host,
                cancellation.clone(),
                capabilities,
            )) as Arc<dyn HostCalls>
        });
        let hosted = host_calls.is_some();
        let mut program = Program::new(
            self.limits.isolate(),
            host_calls,
            Some(cancellation.clone()),
        )?;
        program.set_global_json("args", args_json)?;
        program.set_global_json(
            "__workerModels",
            &serde_json::to_string(&serde_json::json!({
                "predatesRoleWork": hosted && models.predates_role_work,
                "keys": models.keys,
                "families": models.families,
                "familyNames": models.family_names,
            }))
            .map_err(|error| WorkflowEngineError::Runtime(error.to_string()))?,
        )?;
        program.execute("swage:worker-model", ROLE_PRELUDE.to_owned())?;
        // The defaults header is a JavaScript object literal, evaluated as one.
        program.execute(
            "swage:workflow-defaults",
            format!(
                "globalThis.__defaults = {};",
                defaults_json.as_deref().unwrap_or("{}")
            ),
        )?;
        if hosted {
            // The shim defines a host global only for a granted capability;
            // the host refuses the call as well (host_calls.rs).
            program.set_global_json(
                "__capabilities",
                &serde_json::json!({
                    "delivery": capabilities.delivery,
                    "composition": capabilities.composition,
                    "capturedSources": capabilities.captured_sources,
                })
                .to_string(),
            )?;
            program.execute("swage:workflow-host", HOST_SHIM.to_owned())?;
        } else {
            // With no host there is no shim to take the role prelude's
            // private door, so it is closed here.
            program.execute(
                "swage:role-work-door",
                "delete globalThis.__swageRoleWork;".to_owned(),
            )?;
        }

        let pending = program.execute(
            "swage:workflow",
            format!(
                "(async () => {{ try {{ const value = await (async () => {{ {source} }})(); return JSON.stringify({{ result: JSON.stringify(value === undefined ? null : value) }}); }} catch (error) {{ if (error && typeof error.__swageAgentCallReference === 'string') return JSON.stringify({{ agent_call: {{ host_reference: error.__swageAgentCallReference, message: String(error.name) + ': ' + String(error.message), stack: typeof error.stack === 'string' ? error.stack : null }} }}); throw error; }} }})()",
            ),
        )?;
        // The program holds the cancellation token: it ends running JavaScript
        // and a wait on a host call alike, surfacing as `Cancelled`.
        let output = program.settle_to_string(pending).await?;
        let envelope: serde_json::Value = serde_json::from_str(&output)
            .map_err(|error| WorkflowEngineError::Script(error.to_string()))?;
        if let Some(failure) = envelope.get("agent_call") {
            return Err(WorkflowEngineError::AgentCall {
                host_reference: failure
                    .get("host_reference")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                message: failure
                    .get("message")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("AgentCallError: agent call failed")
                    .to_owned(),
                stack: failure
                    .get("stack")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned),
            });
        }
        envelope
            .get("result")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| {
                WorkflowEngineError::Script("workflow result envelope is malformed".into())
            })
    }
}

/// What a script reads about its model roles, evaluated before anything else
/// of the script's. It holds two different things and keeps them apart.
///
/// `workerModel(role)` and `workerFamily(role)` are the bindings the run
/// started with: what a script chooses by before any worker has run, such as
/// an effort level. They never say which model did the work.
///
/// `roleWork(role)` and `familiesDiffer(a, b)` are made from the calls that
/// were named as a role's work and from what the host recorded as answering
/// each. The count lives here, in the script's own memory, and is written
/// nowhere: a resumed run executes the script again from its start against
/// the journalled reply to every call, so the same replies build the same
/// count. The shim reports each call through `__swageRoleWork`, which it
/// takes and deletes before the script's own source is evaluated.
const ROLE_PRELUDE: &str = r#"
(() => {
                const { keys, families, familyNames, predatesRoleWork } = globalThis.__workerModels;
                const hasOwn = Object.hasOwn;
                delete globalThis.__workerModels;
                const known = (name) => {
                    if (typeof name !== "string" || !hasOwn(keys, name)) {
                        const error = new Error(`no model role '${name}' applied when this run started`);
                        error.name = "InvalidAgentOptionError";
                        throw error;
                    }
                    return name;
                };
                // null is a call's own "no model named": it overrides a
                // default the script's header gives, as undefined would not.
                globalThis.workerModel = (name) => keys[known(name)];
                globalThis.workerFamily = (name) => families[known(name)] ?? null;
                globalThis.isModelFamily = (word) =>
                    typeof word === "string" && familyNames.includes(word);
                // One tally for each role that has had a call: the calls made
                // as its work, those that answered, and the distinct models
                // and families that answered, in the order first seen. An
                // answer whose model or family the host could not name is
                // remembered as such, since it leaves the role's single model
                // or family unknown.
                const tallies = new Map();
                const tallyFor = (role) => {
                    let tally = tallies.get(role);
                    if (tally === undefined) {
                        tally = {
                            calls: 0,
                            answered: 0,
                            models: [],
                            families: [],
                            unnamedModel: false,
                            unknownFamily: false,
                        };
                        tallies.set(role, tally);
                    }
                    return tally;
                };
                Object.defineProperty(globalThis, "__swageRoleWork", {
                    configurable: true,
                    value: {
                        predatesRoleWork,
                        model: (role) => keys[known(role)],
                        // Counts one call as the role's work and returns the
                        // function its reply is reported through. A call that
                        // threw never reports, and one that settled with no
                        // answer reports null: both stay calls that did not
                        // answer.
                        begin: (role) => {
                            const tally = tallyFor(known(role));
                            tally.calls += 1;
                            return (answeredBy) => {
                                if (answeredBy === null || answeredBy === undefined) return;
                                tally.answered += 1;
                                const model = answeredBy.model ?? null;
                                const family = answeredBy.family ?? null;
                                if (model === null) tally.unnamedModel = true;
                                else if (!tally.models.includes(model)) tally.models.push(model);
                                if (family === null) tally.unknownFamily = true;
                                else if (!tally.families.includes(family)) tally.families.push(family);
                            };
                        },
                    },
                });
                globalThis.roleWork = (name) => {
                    const tally = tallyFor(known(name));
                    return {
                        calls: tally.calls,
                        answered: tally.answered,
                        models: [...tally.models],
                        families: [...tally.families],
                        model: !tally.unnamedModel && tally.models.length === 1
                            ? tally.models[0]
                            : null,
                        family: !tally.unknownFamily && tally.families.length === 1
                            ? tally.families[0]
                            : null,
                    };
                };
                // One side of a comparison: role names, single calls'
                // `answeredBy` records, or an array mixing them. A null
                // record is a call that did not answer and adds nothing.
                const sideOf = (work) => {
                    const side = { answered: 0, unknownFamily: false, families: new Set() };
                    for (const part of Array.isArray(work) ? work : [work]) {
                        if (part === null || part === undefined) continue;
                        if (typeof part === "object") {
                            side.answered += 1;
                            if (typeof part.family === "string") side.families.add(part.family);
                            else side.unknownFamily = true;
                            continue;
                        }
                        const tally = tallyFor(known(part));
                        side.answered += tally.answered;
                        if (tally.unknownFamily) side.unknownFamily = true;
                        for (const family of tally.families) side.families.add(family);
                    }
                    return side;
                };
                // The one definition of "checked by a second family": both
                // sides answered, every answer on both came from a model
                // whose family is known, and no family answered on both.
                globalThis.familiesDiffer = (first, second) => {
                    const left = sideOf(first);
                    const right = sideOf(second);
                    if (left.answered === 0 || right.answered === 0) return false;
                    if (left.unknownFamily || right.unknownFamily) return false;
                    for (const family of left.families) {
                        if (right.families.has(family)) return false;
                    }
                    return true;
                };
                // A script can check for the helpers before calling them.
                // Keep the same globals until the recorded work ends.
                if (predatesRoleWork) {
                    const helpers = { roleWork, familiesDiffer, isModelFamily };
                    for (const name of Object.keys(helpers)) delete globalThis[name];
                    globalThis.__swageRoleWork.helpers = helpers;
                }
})();
"#;

/// The script-facing surface, evaluated before the workflow source once a
/// host is present. The first block binds each `__name` host function to a
/// named call through the isolate's door — a granted capability's function is
/// defined, an ungranted one is left `undefined` — and the rest builds the
/// public globals (`agent`, `agentStart`, `wait`, `pipeline`, `parallel`,
/// `budget`, `log`, …) on them.
const HOST_SHIM: &str = r#"
(() => {
                        // Everything here is closure-scoped: the workflow
                        // source sees only what is assigned to globalThis
                        // below, never the door or the raw call functions.
                        const __host = globalThis.__swageHost;
                        delete globalThis.__swageHost;
                        // The role prelude's door: how a call is counted as
                        // a role's work. Taken here so the script never
                        // holds it.
                        const __roles = globalThis.__swageRoleWork;
                        delete globalThis.__swageRoleWork;
                        const __call = (name, ...args) => __host.call(name, JSON.stringify(args));
                        const __unwrapSync = (json) => {
                            const response = JSON.parse(json);
                            if (!response.ok) {
                                const error = new Error(response.error.message);
                                error.name = response.error.name;
                                throw error;
                            }
                            return response.value;
                        };
                        const __callSync = (name, ...args) => __unwrapSync(__host.callSync(name, JSON.stringify(args)));
                        const __agent = (prompt, optionsJson) => __call("agent", prompt, optionsJson);
                        const __workerPlacements = () => __call("workerPlacements");
                        const __workerOpen = (optionsJson) => __call("workerOpen", optionsJson);
                        const __workerClose = (workerId) => __call("workerClose", workerId);
                        const __workerStaleness = (workerId) => __call("workerStaleness", workerId);
                        const __timer = (timerMs, timerId) => __call("timer", timerMs, timerId);
                        const __confirmTimer = (timerId) => __call("confirmTimer", timerId);
                        const __postEvent = (kind, payloadJson) => __call("postEvent", kind, payloadJson);
                        const __awaitEvent = (requestJson) => __call("awaitEvent", requestJson);
                        const __hold = (requestJson) => __call("hold", requestJson);
                        const __gate = (requestJson) => __call("gate", requestJson);
                        const __deliverEvents = (selectionJson) => __call("deliverEvents", selectionJson);
                        const __budgetSnapshot = () => __call("budgetSnapshot");
                        const __log = (message) => { __callSync("log", message); };
                        const __phase = (title) => { __callSync("phase", title); };
                        const __abandonTimer = (timerId) => { __callSync("abandonTimer", timerId); };
                        // The cursor advances past the release's last command
                        // once per replay. From then on all calls are current.
                        let legacyOptions = true;
                        const replayingLegacyOptions = () =>
                            legacyOptions &&= __callSync("legacyWorkerOptions");
                        const beforeRoleWork = legacy => legacy && __roles.predatesRoleWork;
                        const readReply = json => {
                            if (__roles.helpers && !replayingLegacyOptions()) {
                                for (const [name, helper] of Object.entries(__roles.helpers)) {
                                    if (!Object.hasOwn(globalThis, name)) Reflect.set(globalThis, name, helper);
                                }
                                delete __roles.helpers;
                            }
                            return JSON.parse(json);
                        };
                        const __budgetSpent = () => __callSync("budgetSpent");
                        const __budgetRemaining = () => {
                            const remaining = __callSync("budgetRemaining");
                            return remaining === null ? undefined : remaining;
                        };
                        let __workflow, __deliver, __capturedSources;
                        if (__capabilities.composition) {
                            __workflow = (name, argsJson) => __call("workflow", name, argsJson);
                        }
                        if (__capabilities.delivery) {
                            __deliver = (payloadJson) => __call("deliver", payloadJson);
                        }
                        if (__capabilities.capturedSources) {
                            __capturedSources = () => __call("capturedSources");
                        }
                        delete globalThis.__capabilities;
                        const unwrapHostResponse = (json) => {
                            const response = readReply(json);
                            if (!response.ok) {
                                const error = new Error(response.error.message);
                                error.name = response.error.name;
                                if (response.error.pre_spawn === true) {
                                    Object.defineProperty(error, "__swagePreSpawnAuthorError", { value: true });
                                }
                                throw error;
                            }
                            return response.value;
                        };
                        const identifiedAgentEnvelopes = new WeakSet();
                        const markIdentifiedAgentEnvelope = (value, beforeRoles) => {
                            if (value !== null && typeof value === "object") {
                                // Only the envelope is Swage's. The answer itself
                                // may have a field of its own by the same name.
                                if (beforeRoles) delete value.answeredBy;
                                identifiedAgentEnvelopes.add(value);
                            }
                            return value;
                        };
                        // Agent responses carry a continuation token beside the
                        // value; only agentStart handles surface it.
                        const unwrapAgentResponse = (json, request, beforeRoles) => {
                            const response = readReply(json);
                            if (!response.ok) {
                                const error = new Error(response.error.message);
                                error.name = response.error.name;
                                if (response.error.pre_spawn === true) {
                                    Object.defineProperty(error, "__swagePreSpawnAuthorError", { value: true });
                                }
                                if (typeof response.error.host_reference === "string") {
                                    Object.defineProperty(error, "__swageAgentCallReference", {
                                        value: response.error.host_reference,
                                    });
                                }
                                if (request.identity === true && response.error.agent_call_admitted === true) {
                                    Object.defineProperty(error, "__swageAgentCallIdentity", {
                                        value: {
                                            label: request.label ?? null,
                                            phase: request.phase ?? null,
                                            beforeRoles,
                                        },
                                    });
                                }
                                throw error;
                            }
                            return {
                                value: request.identity === true
                                    ? markIdentifiedAgentEnvelope(response.value, beforeRoles)
                                    : response.value,
                                session: response.session ?? null,
                                workingDirectory: response.working_directory ?? null,
                                // Present only on a call that answered: a
                                // schema that ran out of attempts settles
                                // with a value and nobody behind it.
                                answeredBy: response.answered_by ?? null,
                            };
                        };
                        // Script-level defaults fill options a call site leaves
                        // unset; only *defined* call-site values override, so a
                        // conditional spread leaving `model: undefined` still
                        // falls back to the default it was meant to.
                        const isJsonValue = (candidate, seen = new Set()) => {
                            if (candidate === null) return true;
                            switch (typeof candidate) {
                                case "boolean":
                                case "string": return true;
                                case "number": return Number.isFinite(candidate);
                                case "object":
                                    if (seen.has(candidate)) return false;
                                    seen.add(candidate);
                                    const valid = Array.isArray(candidate)
                                        ? candidate.every((value) => isJsonValue(value, seen))
                                        : Object.getPrototypeOf(candidate) === Object.prototype
                                            && Object.values(candidate).every((value) => isJsonValue(value, seen));
                                    seen.delete(candidate);
                                    return valid;
                                default: return false;
                            }
                        };
                        const mergeDefaults = (options, header = __defaults) => {
                            const merged = { ...header };
                            for (const key of Object.keys(options)) {
                                if (options[key] !== undefined) merged[key] = options[key];
                            }
                            return merged;
                        };
                        // `role` names a call as one model role's work: it
                        // runs on that role's model and is counted in
                        // roleWork(role). Naming a model beside it would say
                        // two things, so that is refused. A call's own
                        // options decide before the header's: a call naming
                        // its own model is not the header role's work, and
                        // one naming its own role does not run on the
                        // header's model. `merged` is left with no `role`,
                        // which the host is never sent.
                        const settleRole = (merged, options, header = __defaults) => {
                            const own = options.role !== undefined;
                            const role = (own || options.model === undefined)
                                ? (merged.role ?? null)
                                : null;
                            delete merged.role;
                            if (role === null) return null;
                            if ((own ? options : header).model !== undefined) {
                                const error = new Error(
                                    `opts.role and opts.model cannot both be given: work done as role '${role}' runs on that role's model`
                                );
                                error.name = "InvalidAgentOptionError";
                                throw error;
                            }
                            merged.model = __roles.model(role);
                            return role;
                        };
                        const beginRoleCall = (role) => role === null ? () => {} : __roles.begin(role);
                        // Everything about a worker that is settled as it
                        // opens: what `session()` takes, and what the header
                        // gives a worker once and never again.
                        const creationBeforeRoles = new Set([
                            "agent", "task", "tools", "skills", "model", "fallbackModel",
                            "effort", "cwd", "isolation", "label",
                        ]);
                        const releaseCreationOptions = new Set([...creationBeforeRoles, "role"]);
                        const briefingOptions = ["elements", "variables", "assembly"];
                        const workerCreationOptions = new Set([...releaseCreationOptions, ...briefingOptions]);
                        const creationOptionsFor = legacy => {
                            if (beforeRoleWork(legacy)) return creationBeforeRoles;
                            return legacy ? releaseCreationOptions : workerCreationOptions;
                        };
                        // What the header still gives a turn of a held worker.
                        const heldTurnHeader = () => {
                            const header = { ...__defaults };
                            for (const key of workerCreationOptions) delete header[key];
                            return header;
                        };
                        // Host replies use canonical UUIDs. On a miss, ask the
                        // same parser that reads the request about other forms.
                        const byUuid = (index, id) => id == null ? undefined :
                            index.get(id) ?? index.get(__callSync("canonicalUuid", String(id)));
                        // What each worker this run can go back to was opened
                        // with, by its session.
                        const openedWorkers = new Map();
                        const rememberWorker = (session, opened) => {
                            if (session && !openedWorkers.has(session.session_id)) {
                                openedWorkers.set(session.session_id, opened);
                            }
                        };
                        // The options a continued call repeats as the worker was
                        // opened with them, and those it leaves out because the
                        // worker's session already has them. The rest a call
                        // chooses each time, so the header goes on giving them.
                        const continuedCall = {
                            repeats: ["agent", "tools", "skills"],
                            omits: ["task", "model", "role", "cwd", "isolation"],
                        };
                        // The header as it stands for a call that goes on with a
                        // worker: what the header gives a new worker is not a
                        // change asked of one already open.
                        const continuedHeader = (opened) => {
                            const header = { ...__defaults };
                            const { repeats, omits } = continuedCall;
                            for (const key of omits) delete header[key];
                            for (const key of repeats) {
                                if (header[key] === undefined) continue;
                                header[key] = opened?.options[key] ?? null;
                            }
                            return header;
                        };
                        // A variable map has no order. Elements are an ordered
                        // list. Both belong to the worker, even when the script
                        // edits its options or the copy on the public handle.
                        const sameBriefing = (key, a, b) => {
                            if (a == null || b == null) return a == null && b == null;
                            if (key === "elements") {
                                return Array.isArray(a) && Array.isArray(b) &&
                                    a.length === b.length && a.every((v, i) => v === b[i]);
                            }
                            if (key === "variables") {
                                return typeof a === "object" && typeof b === "object" &&
                                    !Array.isArray(a) && !Array.isArray(b) &&
                                    Object.keys(a).length === Object.keys(b).length &&
                                    Object.keys(a).every(k => Object.hasOwn(b, k) && a[k] === b[k]);
                            }
                            return a === b;
                        };
                        // Returns the request the host is sent and the role
                        // the call is counted under, if it named one.
                        const buildAgentRequest = (options, turnHeader, legacy) => {
                            const session = options.session ?? null;
                            const opened = byUuid(openedWorkers, session?.session_id);
                            const header = turnHeader ?? (session === null ? __defaults : continuedHeader(opened));
                            const merged = mergeDefaults(options, header);
                            // Leave role in the ordinary option checks for a
                            // release that refused it, in its original order.
                            let role = beforeRoleWork(legacy) ? null : settleRole(merged, options, header);
                            // Work the header gives a role is that role's in every
                            // turn: the one the worker was opened for.
                            if (turnHeader === undefined && session !== null
                                && __defaults.role != null
                                && options.role === undefined && options.model === undefined) {
                                role = opened?.role ?? null;
                            }
                            const knownOptions = new Set([
                                "agent", "task", "tools", "skills", "model", "fallbackModel", "effort", "minEffort",
                                "timeoutMs", "cwd", "isolation", "schema", "maxAttempts", "label", "phase", "identity",
                                "session", "worker", "elements", "variables", "assembly",
                            ]);
                            for (const key of Object.keys(merged)) {
                                if (!knownOptions.has(key)) {
                                    const error = new Error(`unknown agent() option '${key}'`);
                                    error.name = "UnknownAgentOptionError";
                                    throw error;
                                }
                            }
                            if (merged.agent !== undefined && merged.agent !== null && !merged.agent) {
                                const error = new Error("opts.agent is required");
                                error.name = "AgentRequiredError";
                                throw error;
                            }
                            // Name-list options are coerced per element below,
                            // so a non-array would otherwise fail as a bare
                            // TypeError — unrecognisable to fan-out as the
                            // author error it is.
                            for (const key of ["tools", "skills"]) {
                                const value = merged[key];
                                if (value === undefined || value === null) continue;
                                if (!Array.isArray(value)) {
                                    const error = new Error(`opts.${key} must be an array of names`);
                                    error.name = "InvalidAgentOptionError";
                                    throw error;
                                }
                            }
                            for (const [key, type] of [["phase", "string"], ["identity", "boolean"]]) {
                                const value = merged[key];
                                if (value !== undefined && value !== null && typeof value !== type) {
                                    const error = new TypeError(`opts.${key} must be a ${type}`);
                                    error.name = "InvalidAgentOptionError";
                                    throw error;
                                }
                            }
                            const request = {
                                prompt: "",
                                ...(merged.agent === undefined || merged.agent === null
                                    ? {}
                                    : { agent: merged.agent }),
                                ...(merged.task === undefined || merged.task === null
                                    ? {}
                                    : { task: String(merged.task) }),
                                ...(merged.tools === undefined || merged.tools === null
                                    ? {}
                                    : { tools: merged.tools.map(String) }),
                                ...(merged.skills === undefined || merged.skills === null
                                    ? {}
                                    : { skills: merged.skills.map(String) }),
                                model: merged.model ?? null,
                                ...(merged.fallbackModel === undefined || merged.fallbackModel === null
                                    ? {}
                                    : { fallback_model: String(merged.fallbackModel) }),
                                ...(merged.effort === undefined || merged.effort === null
                                    ? {}
                                    : { effort: String(merged.effort) }),
                                ...(merged.minEffort === undefined || merged.minEffort === null
                                    ? {}
                                    : { min_effort: String(merged.minEffort) }),
                                ...(merged.timeoutMs === undefined || merged.timeoutMs === null
                                    ? {}
                                    : { timeout_ms: merged.timeoutMs }),
                                ...(merged.cwd === undefined || merged.cwd === null
                                    ? {}
                                    : { cwd: String(merged.cwd) }),
                                ...(merged.isolation === undefined || merged.isolation === null
                                    ? {}
                                    : { isolation: String(merged.isolation) }),
                                schema: merged.schema ?? null,
                                max_attempts: merged.maxAttempts ?? 3,
                                label: merged.label ?? null,
                                phase: merged.phase ?? null,
                                ...(merged.identity === undefined || merged.identity === null
                                    ? {}
                                    : { identity: merged.identity }),
                                session: merged.session ?? null,
                                ...(merged.worker === undefined || merged.worker === null
                                    ? {}
                                    : { worker: String(merged.worker) }),
                                elements: merged.elements ?? null,
                                variables: merged.variables ?? null,
                                assembly: merged.assembly ?? null,
                            };
                            return { request, role };
                        };
                        const agentRequestJson = (request, caller) => {
                            if (!isJsonValue(request)) {
                                const error = new TypeError(`${caller}() options must be JSON values`);
                                error.name = "InvalidAgentOptionError";
                                throw error;
                            }
                            return JSON.stringify(request);
                        };
                        const validateAgentOptions = (options, caller) => {
                            if (options === null || typeof options !== "object" || Array.isArray(options)) {
                                const error = new TypeError(`${caller}() options must be an object`);
                                error.name = "InvalidAgentOptionError";
                                throw error;
                            }
                        };
                        const validateAgentPrompt = (prompt, caller) => {
                            if (typeof prompt !== "string") {
                                const error = new TypeError(`${caller} prompt must be a string`);
                                error.name = "InvalidAgentPromptError";
                                throw error;
                            }
                        };
                        globalThis.workerPlacements = async () => {
                            const response = readReply(await __workerPlacements());
                            if (!response.ok) {
                                const error = new Error(response.error);
                                error.name = "WorkerPlacementError";
                                throw error;
                            }
                            return response.value;
                        };
                        // A held worker: a party the script returns to, not
                        // a fresh instance per call. Model, effort, placement
                        // and requested grants are fixed here, at creation;
                        // each turn shares everything the worker has already
                        // seen. Grants are not frozen with them — the turn
                        // path re-derives effective authority every turn.
                        // What a single turn may vary. Everything else about
                        // a worker was settled when it opened, so a bigger
                        // model or more effort is a new worker, not a switch.
                        const workerTurnOptions = new Set([
                            "schema", "maxAttempts", "timeoutMs", "label",
                        ]);
                        const heldWorkerError = (message) => {
                            const error = new Error(message);
                            error.name = "HeldWorkerError";
                            return error;
                        };
                        const heldWorkerStates = new Map();
                        const requireWorker = (worker, caller) => {
                            if (!worker || typeof worker.workerId !== "string") {
                                throw heldWorkerError(`${caller} requires a worker from session()`);
                            }
                            // A script may have caught a release's exact-string
                            // handle check before it parked.
                            const state = replayingLegacyOptions()
                                ? heldWorkerStates.get(worker.workerId)
                                : byUuid(heldWorkerStates, worker.workerId);
                            if (!state) {
                                throw heldWorkerError(`${caller} requires a worker from session()`);
                            }
                            return state;
                        };
                        const workerForCall = options => byUuid(heldWorkerStates, options.worker) ??
                            byUuid(openedWorkers, options.session?.session_id)?.held;
                        const workerView = state => state.release && replayingLegacyOptions() ? state.release : state;
                        globalThis.session = async (options = {}) => {
                            // Script-wide defaults may also contain per-turn
                            // controls such as maxAttempts. Opening a worker
                            // consumes only creation defaults; send() applies
                            // turn controls when there is a turn to govern.
                            const legacy = replayingLegacyOptions();
                            const creationOptions = creationOptionsFor(legacy);
                            const allDefaults = mergeDefaults({});
                            const merged = {};
                            for (const key of creationOptions) {
                                if (allDefaults[key] !== undefined) merged[key] = allDefaults[key];
                            }
                            for (const key of Object.keys(options)) {
                                if (options[key] !== undefined) merged[key] = options[key];
                            }
                            for (const key of Object.keys(merged)) {
                                if (!creationOptions.has(key)) {
                                    throw heldWorkerError(
                                        `unknown session() option '${key}'`
                                    );
                                }
                            }
                            // A worker opened as a role's work runs on that
                            // role's model, and every turn sent to it counts
                            // as that role's.
                            const role = beforeRoleWork(legacy) ? null : settleRole(merged, options);
                            const open = {
                                ...(merged.agent === undefined || merged.agent === null
                                    ? {} : { agent: String(merged.agent) }),
                                ...(merged.task === undefined || merged.task === null
                                    ? {} : { task: String(merged.task) }),
                                ...(merged.tools === undefined || merged.tools === null
                                    ? {} : { tools: merged.tools.map(String) }),
                                ...(merged.skills === undefined || merged.skills === null
                                    ? {} : { skills: merged.skills.map(String) }),
                                ...(merged.model === undefined || merged.model === null
                                    ? {} : { model: String(merged.model) }),
                                ...(merged.fallbackModel === undefined || merged.fallbackModel === null
                                    ? {} : { fallback_model: String(merged.fallbackModel) }),
                                ...(merged.effort === undefined || merged.effort === null
                                    ? {} : { effort: String(merged.effort) }),
                                ...(merged.cwd === undefined || merged.cwd === null
                                    ? {} : { cwd: String(merged.cwd) }),
                                ...(merged.isolation === undefined || merged.isolation === null
                                    ? {} : { isolation: String(merged.isolation) }),
                                ...(merged.label === undefined || merged.label === null
                                    ? {} : { label: String(merged.label) }),
                            };
                            const briefing = {};
                            for (const key of briefingOptions) {
                                const value = legacy ? allDefaults[key] : merged[key];
                                if (value != null) briefing[key] = value;
                            }
                            const snapshot = JSON.parse(agentRequestJson(briefing, "session"));
                            const opened = unwrapHostResponse(await __workerOpen(JSON.stringify(open)));
                            // What its briefing is made of goes with each turn
                            // and is kept here: the opening's record is matched
                            // again when a run goes on after an upgrade, so it
                            // stays in the form it has had.
                            const original = opened.creation ?? open;
                            const creation = { ...original, ...snapshot };
                            const state = {
                                id: opened.worker_id,
                                creation,
                                closing: null,
                                role,
                                session: null,
                                turns: 0,
                                answeredBy: null,
                                closed: false,
                                busy: false,
                            };
                            // Release scripts saw the opening alone and only
                            // send() advanced their handle. Keep that view for
                            // replay, apart from the worker all routes resume.
                            if (legacy) {
                                state.release = {
                                    creation: JSON.parse(JSON.stringify(original)),
                                    session: null, turns: 0, answeredBy: null, busy: false,
                                };
                            }
                            heldWorkerStates.set(opened.worker_id, state);
                            const worker = {
                                workerId: opened.worker_id,
                                label: creation.label ?? null,
                            };
                            const answer = {enumerable: true, get: () => workerView(state).answeredBy};
                            Object.defineProperties(worker, {
                                creation: {enumerable: true, get: () => workerView(state) === state
                                    ? JSON.parse(JSON.stringify(state.creation)) : state.release.creation},
                                session: {enumerable: true, get: () => workerView(state) === state
                                    ? state.session && {...state.session} : state.release.session},
                                turns: {enumerable: true, get: () => workerView(state).turns},
                                // Who answered the latest turn: its model and
                                // family, and null where that turn did not
                                // answer or none has been sent.
                                ...(beforeRoleWork(legacy) ? {} : {answeredBy: answer}),
                                closed: {enumerable: true, get: () => state.closed},
                                busy: {enumerable: true, get: () => workerView(state).busy},
                            });
                            if (beforeRoleWork(legacy)) {
                                // An old handle gains attribution on its first
                                // fresh turn, if the script still allows it.
                                state.showAnswer = () => {
                                    if (!Object.hasOwn(worker, "answeredBy")) {
                                        Reflect.defineProperty(worker, "answeredBy", answer);
                                    }
                                };
                            }
                            return worker;
                        };
                        const validateSendOptions = (options, legacy) => {
                            for (const key of Object.keys(options)) {
                                if (options[key] === undefined) continue;
                                // A turn option is admitted even where creation
                                // accepts the same key: a label names the turn
                                // in the record without touching the worker's
                                // envelope.
                                if (workerTurnOptions.has(key)) continue;
                                if (creationOptionsFor(legacy).has(key)) {
                                    throw heldWorkerError(
                                        `'${key}' is fixed when a worker is created; open a new worker instead of changing it mid-session`
                                    );
                                }
                                throw heldWorkerError(`unknown send() option '${key}'`);
                            }
                        };
                        const heldTurn = (state, options, legacy) => {
                            const view = legacy ? state.release : state;
                            if (state.closed || (!legacy && state.closing)) {
                                throw heldWorkerError("this worker is closed; open a new one to keep working");
                            }
                            if (view.busy) {
                                throw heldWorkerError("this worker is already taking a turn; a worker's turns are sequential");
                            }
                            const { fallback_model, ...creation } = view.creation;
                            if (!legacy) {
                                for (const key of briefingOptions) {
                                    if (options[key] !== undefined && !sameBriefing(key, creation[key], options[key])) {
                                        throw heldWorkerError(`the worker fixes ${key} at creation`);
                                    }
                                }
                                if (options.role !== undefined && options.role !== state.role) {
                                    throw heldWorkerError("the worker fixes its role at creation");
                                }
                            }
                            // Inherit even when the script named just the worker id.
                            // The gateway checks explicit changes against the opening.
                            const header = legacy ? {...__defaults} : heldTurnHeader();
                            Object.assign(header, creation, {worker: state.id, session: view.session});
                            if (!beforeRoleWork(legacy)) header.role = null;
                            if (fallback_model != null) header.fallbackModel = fallback_model;
                            if (view.session !== null) {
                                delete header.model;
                                delete header.cwd;
                                delete header.isolation;
                                delete header.fallbackModel;
                            }
                            const { request } = buildAgentRequest(options, header, legacy);
                            return { request, role: state.role };
                        };
                        // Every route takes the worker before dispatch and gives
                        // it back when the reply (including a failure) settles.
                        // agentStart validates synchronously and exposes the
                        // handle. agent and send return only its result promise.
                        const startCall = (caller, prompt, options, worker) => {
                            const legacy = replayingLegacyOptions();
                            // A caught refusal can itself be input to the next
                            // recorded call. Keep the release validation order.
                            const releaseSend = legacy && caller === "send";
                            let state = releaseSend ? requireWorker(worker, "send()") : undefined;
                            validateAgentPrompt(prompt, caller);
                            if (!releaseSend) validateAgentOptions(options, caller);
                            if (caller === "send") {
                                state ??= requireWorker(worker, "send()");
                                validateSendOptions(options, legacy);
                                const creation = legacy ? state.release.creation : state.creation;
                                options = {...options, label: options.label ?? creation.label};
                            } else if (!legacy) {
                                state = workerForCall(options);
                            }
                            const { request, role } = state
                                ? heldTurn(state, options, legacy)
                                : buildAgentRequest(options, legacy ? __defaults : undefined, legacy);
                            // A direct call in a release built an ordinary
                            // request. Bind the result without rewriting it.
                            if (legacy && !releaseSend) state = workerForCall(request);
                            const requestJson = releaseSend ? JSON.stringify(request) : agentRequestJson(request, caller);
                            const beforeRoles = beforeRoleWork(legacy);
                            const handle = {
                                label: request.label,
                                done: false,
                                session: legacy ? request.session : request.session && {...request.session},
                                workingDirectory: null,
                                ...(beforeRoles ? {} : {answeredBy: null}),
                            };
                            if (!legacy && state?.showAnswer) {
                                state.showAnswer();
                                delete state.showAnswer;
                            }
                            const answered = beginRoleCall(role);
                            const turns = state ? [state] : [];
                            if (releaseSend) turns.push(state.release);
                            for (const turn of turns) {
                                turn.busy = true;
                                turn.answeredBy = null;
                            }
                            handle.result = (async () => {
                                let json, response;
                                try {
                                    json = await __agent(prompt, requestJson);
                                    response = unwrapAgentResponse(json, request, beforeRoles);
                                    handle.session = response.session ?? handle.session;
                                    handle.workingDirectory = response.workingDirectory;
                                    if (!beforeRoles) handle.answeredBy = response.answeredBy;
                                    for (const turn of turns) {
                                        if (response.session) turn.session = {...response.session};
                                        turn.turns += 1;
                                        turn.answeredBy = response.answeredBy;
                                    }
                                    rememberWorker(response.session, {held: state, options: request, role});
                                    answered(response.answeredBy);
                                    return response.value;
                                } finally {
                                    // A release handle stayed unfinished if
                                    // the reply itself reported an error.
                                    handle.done = !legacy || json === undefined || response !== undefined;
                                    for (const turn of turns) turn.busy = false;
                                }
                            })();
                            return handle;
                        };
                        const callResult = (...args) => {
                            try { return startCall(...args).result; }
                            catch (error) { return Promise.reject(error); }
                        };
                        globalThis.send = (worker, prompt, options = {}) => callResult("send", prompt, options, worker);
                        globalThis.agent = (prompt, options = {}) => callResult("agent", prompt, options);
                        globalThis.agentStart = (prompt, options = {}) => {
                            const handle = startCall("agentStart", prompt, options);
                            // A wait() loser's rejection is observed by no one.
                            handle.result.catch(() => {});
                            return handle;
                        };
                        globalThis.close = async (worker) => {
                            const state = requireWorker(worker, "close()");
                            if (state.closed) return;
                            if (workerView(state).busy) {
                                throw heldWorkerError("this worker is already taking a turn; close it after the turn settles");
                            }
                            const finish = json => {
                                unwrapHostResponse(json);
                                state.closed = true;
                            };
                            // Both releases sent each overlapping close to
                            // the host. Its refusal took no journal position
                            // but could become input to a later command.
                            if (replayingLegacyOptions()) {
                                finish(await __workerClose(state.id));
                                return;
                            }
                            if (state.closing) return state.closing;
                            state.closing = __workerClose(state.id).then(finish);
                            try { await state.closing; }
                            finally { state.closing = null; }
                        };
                        // What the worker's idle gap actually is, against the
                        // threshold of the route its model draws on — recorded
                        // facts, so the script decides warm-continue versus
                        // fresh re-brief on evidence rather than a guess.
                        globalThis.staleness = async (worker) => {
                            requireWorker(worker, "staleness()");
                            const reading = unwrapHostResponse(await __workerStaleness(worker.workerId));
                            return {
                                stale: reading.stale ?? null,
                                idleMs: reading.idle_ms,
                                thresholdMs: reading.threshold_ms ?? null,
                                route: reading.route ?? null,
                            };
                        };
                        // Race completion watches against a journalled host
                        // timer. Resolves {wake:"completion", handle, value}
                        // or {wake:"timer"}. A watched call's own failure is
                        // reported as its wake so the script can act on it.
                        // The journal entry settles on the RACE's verdict,
                        // not the firing: a timer wake is confirmed (entry
                        // completed) before wait() returns, and a beaten
                        // timer is stood down (entry stays started) — so a
                        // completed timer entry means exactly "the timer won
                        // a wait", and replay repeats the winner.
                        let __timerSeq = 0;
                        globalThis.wait = async ({ watches = [], timerMs = null } = {}) => {
                            const legs = watches.map((handle) => handle.result.then(
                                (value) => ({ wake: "completion", handle, value }),
                                (error) => ({ wake: "completion", handle, error }),
                            ));
                            let timerId = null;
                            if (timerMs !== null) {
                                timerId = __timerSeq++;
                                const timerLeg = __timer(timerMs, timerId).then((json) => {
                                    unwrapHostResponse(json);
                                    return { wake: "timer" };
                                });
                                // An abandoned timer's leg rejects after the
                                // race resolved; nobody awaits it by design.
                                timerLeg.catch(() => {});
                                legs.push(timerLeg);
                            }
                            if (legs.length === 0) {
                                const error = new Error("wait() needs at least one watch or a timerMs");
                                error.name = "WaitTimerError";
                                throw error;
                            }
                            const wake = await Promise.race(legs);
                            if (timerId !== null) {
                                if (wake.wake === "timer") {
                                    unwrapHostResponse(await __confirmTimer(timerId));
                                } else {
                                    __abandonTimer(timerId);
                                }
                            }
                            return wake;
                        };
                        if (typeof __workflow !== "undefined") {
                            const workflowArgumentsJson = (args) => {
                                const value = args ?? null;
                                if (!isJsonValue(value)) {
                                    const error = new TypeError("workflow() arguments must be JSON values");
                                    error.name = "WorkflowArgumentsError";
                                    throw error;
                                }
                                return JSON.stringify(value);
                            };
                            globalThis.workflow = async (name, args = null) =>
                                unwrapHostResponse(await __workflow(String(name), workflowArgumentsJson(args)));
                        }
                        if (typeof __deliver !== "undefined") {
                            globalThis.deliver = async (payload, options = {}) => unwrapHostResponse(
                                await __deliver(JSON.stringify({
                                    content: payload.content,
                                    metadata: payload.metadata ?? null,
                                    target: options.target ?? null,
                                }))
                            );
                        }
                        // The run's durable pending-event queue: completions,
                        // failures, and escalations accumulate as data
                        // between lead wakes. postEvent appends (journalled,
                        // exactly-once on resume); gate() asks a cheap model
                        // whether the pending events are worth waking the
                        // lead for — a suppressed event stays pending and
                        // rides the next wake; deliverEvents(upToSeq) stamps
                        // events delivered once a wake has carried them.
                        globalThis.postEvent = async (kind, payload = null) =>
                            unwrapHostResponse(await __postEvent(String(kind), JSON.stringify(payload ?? null)));
                        globalThis.awaitEvent = async ({ kinds }) =>
                            unwrapHostResponse(await __awaitEvent(JSON.stringify({ kinds })));
                        // hold() raises a decision the script cannot make
                        // itself and waits for an agent to answer it
                        // through the granted tool; the run parks meanwhile
                        // rather than holding a worker on the wait.
                        globalThis.hold = async ({ content, verdicts }) =>
                            unwrapHostResponse(await __hold(JSON.stringify({
                                content: String(content ?? ""),
                                verdicts: Array.isArray(verdicts) ? verdicts.map(String) : [],
                            })));
                        globalThis.gate = async (options = {}) =>
                            unwrapHostResponse(await __gate(JSON.stringify({
                                criteria: options.criteria ?? "",
                                model: options.model ?? null,
                            })));
                        globalThis.deliverEvents = async (selection) => {
                            const request = typeof selection === "number" ? { up_to_seq: selection } : selection;
                            const seq = request?.up_to_seq ?? request?.event_seq;
                            if (!Number.isSafeInteger(seq) || seq < 0)
                                throw new Error("RunEventError: event sequence must be a non-negative safe integer");
                            return unwrapHostResponse(await __deliverEvents(JSON.stringify(request)));
                        };
                        const isPreSpawnAuthorError = (error) => error.__swagePreSpawnAuthorError === true || new Set([
                            "UnknownAgentOptionError",
                            "AgentRequiredError",
                            "InvalidAgentOptionError",
                            "InvalidAgentPromptError",
                            "InvalidAgentSchemaError",
                            "WorkflowReferenceError",
                            "WorkflowArgumentsError",
                        ]).has(error.name);
                        const isIdentifiedFailure = (value) => identifiedAgentEnvelopes.has(value)
                            && value.failure !== null;
                        globalThis.parallel = async (thunks) => Promise.all(
                            thunks.map(async (thunk, index) => {
                                try { return await thunk(); }
                                catch (error) {
                                    if (isPreSpawnAuthorError(error)) throw error;
                                    __log(`parallel thunk ${index} failed: ${error.name}: ${error.message}`);
                                    const identity = error.__swageAgentCallIdentity;
                                    if (identity !== undefined) {
                                        return markIdentifiedAgentEnvelope({
                                            label: identity.label,
                                            phase: identity.phase,
                                            output: null,
                                            failure: { message: error.message },
                                            answeredBy: null,
                                        }, identity.beforeRoles);
                                    }
                                    return null;
                                }
                            })
                        );
                        // Per-item stage chains with no cross-item barrier: a
                        // failing item collapses to null at the failing stage
                        // and later stages for it are skipped; other items
                        // proceed unaffected.
                        globalThis.pipeline = async (items, ...stages) => Promise.all(
                            items.map(async (item, index) => {
                                let previous = item;
                                for (let stageIndex = 0; stageIndex < stages.length; stageIndex += 1) {
                                    try {
                                        previous = await stages[stageIndex](previous, item, index);
                                        if (isIdentifiedFailure(previous)) return previous;
                                    } catch (error) {
                                        if (isPreSpawnAuthorError(error)) throw error;
                                        __log(`pipeline item ${index} stage ${stageIndex} failed: ${error.name}: ${error.message}`);
                                        const identity = error.__swageAgentCallIdentity;
                                        if (identity !== undefined) {
                                            return markIdentifiedAgentEnvelope({
                                                label: identity.label,
                                                phase: identity.phase,
                                                output: null,
                                                failure: { message: error.message },
                                                answeredBy: null,
                                            }, identity.beforeRoles);
                                        }
                                        return null;
                                    }
                                }
                                return previous;
                            })
                        );
                        // Synchronous budget reads are live diagnostics — an
                        // unbounded budget reads as undefined, and replay sees
                        // end-state, not what this moment saw. A script that
                        // BRANCHES on budget state must use budgetSnapshot():
                        // journalled, so replay repeats the recorded reading.
                        // The snapshot also names the working and reserved
                        // closing allowances and whether wind-down has begun.
                        globalThis.budget = Object.freeze({
                            spent: () => __budgetSpent(),
                            remaining: () => __budgetRemaining(),
                        });
                        globalThis.budgetSnapshot = async () =>
                            unwrapHostResponse(await __budgetSnapshot());
                        if (typeof __capturedSources === "function") {
                            globalThis.capturedSources = async () =>
                                unwrapHostResponse(await __capturedSources());
                        }
                        globalThis.log = (message) => __log(String(message));
                        globalThis.phase = (title) => __phase(String(title));
                        globalThis.console = { log, warn: log, error: log };
})();
"#;

#[cfg(test)]
mod tests {

    /// The text a run records for a script's own exception reads back as
    /// the exception's first line; any other failure reads back as none.
    #[test]
    fn a_scripts_thrown_message_reads_back_from_the_recorded_failure() {
        let recorded =
            WorkflowEngineError::Script("Error: only signed reports\n    at x:1:2".into())
                .to_string();
        assert_eq!(
            WorkflowEngineError::thrown_by_script(&recorded),
            Some("Error: only signed reports")
        );
        let runtime = WorkflowEngineError::Runtime("no runtime".into()).to_string();
        assert_eq!(WorkflowEngineError::thrown_by_script(&runtime), None);
    }

    use std::{
        collections::VecDeque,
        sync::{
            Mutex,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use async_trait::async_trait;
    use serde_json::{Value, json};

    use super::*;
    use crate::{
        AgentCallRequest, AgentCallResult, AwaitEventRequest, EffectPayload, EffectReceipt,
        EventDelivery, GateRequest, HeldWorkerOpen, HoldRequest, RunEventPost, WorkflowCallRequest,
        WorkflowHostError,
    };
    use swage_protocol::client::workflow::WorkflowCallUsage;

    struct FakeHost {
        outputs: Mutex<VecDeque<Value>>,
        deliveries: Mutex<Vec<EffectPayload>>,
        records: Mutex<Vec<(String, String)>>,
        spent: u64,
        remaining: Option<u64>,
    }

    struct ConcurrentHost {
        active: AtomicUsize,
        peak: AtomicUsize,
    }
    #[async_trait]
    impl WorkflowHost for ConcurrentHost {
        async fn run_agent_call(
            &self,
            _: AgentCallRequest,
            _: Option<crate::host::ResolvedWorkerPlacement>,
            _: CancellationToken,
        ) -> Result<AgentCallResult, WorkflowHostError> {
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(active, Ordering::SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            self.active.fetch_sub(1, Ordering::SeqCst);
            Ok(AgentCallResult {
                output: json!("ok"),
                usage: WorkflowCallUsage::Known {
                    input_tokens: 0,
                    output_tokens: 0,
                },
                working_directory: None,
                served_model: None,
                served_family: None,
                provider_route: None,
                session_id: None,
                thread_id: None,
                turn_id: None,
                worktree: None,
            })
        }
        async fn deliver(
            &self,
            _: EffectPayload,
            _: CancellationToken,
        ) -> Result<EffectReceipt, String> {
            Err("unused".into())
        }
    }

    #[async_trait]
    impl WorkflowHost for FakeHost {
        fn record(&self, kind: &str, message: String) {
            self.records
                .lock()
                .expect("records")
                .push((kind.to_string(), message));
        }

        fn budget_spent(&self) -> u64 {
            self.spent
        }

        fn budget_remaining(&self) -> Option<u64> {
            self.remaining
        }

        async fn run_agent_call(
            &self,
            _: AgentCallRequest,
            _: Option<crate::host::ResolvedWorkerPlacement>,
            _: CancellationToken,
        ) -> Result<AgentCallResult, WorkflowHostError> {
            Ok(AgentCallResult {
                output: self
                    .outputs
                    .lock()
                    .expect("outputs")
                    .pop_front()
                    .expect("scripted output"),
                usage: WorkflowCallUsage::Known {
                    input_tokens: 1,
                    output_tokens: 1,
                },
                working_directory: None,
                served_model: None,
                served_family: None,
                provider_route: None,
                session_id: None,
                thread_id: None,
                turn_id: None,
                worktree: None,
            })
        }

        async fn deliver(
            &self,
            payload: EffectPayload,
            _: CancellationToken,
        ) -> Result<EffectReceipt, String> {
            self.deliveries.lock().expect("deliveries").push(payload);
            Ok(EffectReceipt {
                delivered: true,
                target: "test".into(),
                effect_seq: 0,
            })
        }
    }

    /// Records every request it serves; scripts timer and child-workflow
    /// outcomes so the imported surface (defaults, pipeline, wait,
    /// composition) is observable from the host side.
    fn role_models(keys: &[(&str, Option<&str>)]) -> RoleModels {
        RoleModels {
            predates_role_work: false,
            keys: keys
                .iter()
                .map(|(role, key)| ((*role).to_owned(), key.map(str::to_owned)))
                .collect(),
            families: BTreeMap::new(),
            family_names: ["claude", "gpt", "gemini"].map(str::to_owned).to_vec(),
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_role_given_no_model_overrides_the_header_default_and_names_none() {
        let host = Arc::new(SurfaceHost::new());
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_with_models(
                r#"
                export const defaults = { model: workerModel("cheap") };
                await agent("on the header's model");
                await agent("on none", { model: workerModel("plain") });
                let refusal = null;
                try { workerModel("unknown"); } catch (error) {
                    refusal = `${error.name}: ${error.message}`;
                }
                return [workerModel("plain"), workerFamily("plain"), workerFamily("cheap"), refusal];
                "#,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
                &RoleModels {
                    families: BTreeMap::from([("plain".into(), "gpt".into())]),
                    ..role_models(&[("cheap", Some("small")), ("plain", None)])
                },
            )
            .await
            .expect("role reading run");
        assert_eq!(
            serde_json::from_str::<Value>(&output).unwrap(),
            json!([
                null,
                "gpt",
                null,
                "InvalidAgentOptionError: no model role 'unknown' applied when this run started"
            ])
        );
        let requests = host.agent_requests.lock().unwrap();
        assert_eq!(requests[0].model.as_deref(), Some("small"));
        assert_eq!(requests[1].model, None);
    }

    /// A host whose calls are answered, in order, by the models and families
    /// given: `("opus", Some("claude"))` is a call the host records as
    /// answered by the catalogue model `opus`, of the Claude family.
    fn answered_by(answerers: &[(&str, Option<&str>)]) -> Arc<SurfaceHost> {
        let host = SurfaceHost::new();
        host.answerers.lock().unwrap().extend(
            answerers
                .iter()
                .map(|(model, family)| (Some((*model).to_owned()), family.map(str::to_owned))),
        );
        Arc::new(host)
    }

    async fn run_with_roles(
        host: &Arc<SurfaceHost>,
        models: &RoleModels,
        source: &str,
    ) -> Result<Value, WorkflowEngineError> {
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_with_models(
                source,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
                models,
            )
            .await?;
        Ok(serde_json::from_str(&output).expect("JSON result"))
    }

    /// A role's count is of the calls made as its work: the ones that
    /// answered, with the models and families that answered them, and not
    /// the ones that failed or ran out of schema attempts.
    #[tokio::test(flavor = "current_thread")]
    async fn a_roles_work_counts_the_calls_that_answered_and_who_answered_them() {
        let host = answered_by(&[("opus", Some("claude")), ("opus", Some("claude"))]);
        host.agent_outputs.lock().unwrap().extend([
            Ok(json!("read")),
            Err("provider unavailable".into()),
            Err(WorkflowHostError::SchemaExhausted {
                host_reference: None,
                message: "SchemaExhaustedError: no valid object".into(),
            }),
            Ok(json!("read again")),
        ]);
        let output = run_with_roles(
            &host,
            &role_models(&[("reader", Some("strong")), ("idle", None)]),
            r#"
            const before = roleWork("reader");
            await agent("first", { role: "reader" });
            let thrown = null;
            try { await agent("second", { role: "reader" }); }
            catch (error) { thrown = error.name; }
            const exhausted = await agent("third", { role: "reader", schema: { type: "object" } });
            await agent("fourth", { role: "reader" });
            await agent("nobody's work", {});
            return { before, thrown, exhausted, reader: roleWork("reader"), idle: roleWork("idle") };
            "#,
        )
        .await
        .expect("role work run");
        assert_eq!(
            output,
            json!({
                "before": {
                    "calls": 0, "answered": 0, "models": [], "families": [],
                    "model": null, "family": null,
                },
                "thrown": "AgentCallError",
                "exhausted": null,
                "reader": {
                    "calls": 4, "answered": 2, "models": ["opus"], "families": ["claude"],
                    "model": "opus", "family": "claude",
                },
                "idle": {
                    "calls": 0, "answered": 0, "models": [], "families": [],
                    "model": null, "family": null,
                },
            })
        );
        let requests = host.agent_requests.lock().unwrap();
        assert_eq!(requests.len(), 5);
        assert!(
            requests[..4]
                .iter()
                .all(|request| request.model.as_deref() == Some("strong")),
            "a call named as a role's work runs on the role's model"
        );
        assert_eq!(
            requests[4].model, None,
            "a call naming no role is no role's"
        );
    }

    /// A role whose calls were answered by more than one model, or by a model
    /// whose family is not known, has no single model or family to report.
    #[tokio::test(flavor = "current_thread")]
    async fn a_role_answered_by_two_models_or_an_unknown_family_names_no_single_one() {
        let host = answered_by(&[
            ("opus", Some("claude")),
            ("sol", Some("gpt")),
            ("opus", Some("claude")),
            ("local", None),
        ]);
        let output = run_with_roles(
            &host,
            &role_models(&[("moved", Some("strong")), ("unknown", None)]),
            r#"
            await agent("first", { role: "moved" });
            await agent("second", { role: "moved" });
            await agent("third", { role: "moved" });
            await agent("fourth", { role: "unknown" });
            await agent("fifth", { role: "unknown" });
            return { moved: roleWork("moved"), unknown: roleWork("unknown") };
            "#,
        )
        .await
        .expect("role work run");
        assert_eq!(
            output,
            json!({
                "moved": {
                    "calls": 3, "answered": 3,
                    "models": ["opus", "sol"], "families": ["claude", "gpt"],
                    "model": null, "family": null,
                },
                // The fifth call's answerer is past the end of the host's
                // list: a model the host cannot name, of no known family.
                "unknown": {
                    "calls": 2, "answered": 2, "models": ["local"], "families": [],
                    "model": null, "family": null,
                },
            })
        );
    }

    /// Two roles' work was done by different families only where both
    /// answered, every answer came from a known family, and no family
    /// answered on both sides.
    #[tokio::test(flavor = "current_thread")]
    async fn families_differ_only_where_both_sides_answered_from_known_and_separate_families() {
        let host = answered_by(&[
            ("opus", Some("claude")),
            ("sol", Some("gpt")),
            ("haiku", Some("claude")),
            ("local", None),
            ("sol", Some("gpt")),
            ("opus", Some("claude")),
        ]);
        host.agent_outputs.lock().unwrap().extend([
            Ok(json!("claude one")),
            Ok(json!("gpt one")),
            Ok(json!("claude two")),
            Ok(json!("unknown")),
            Ok(json!("mixed gpt")),
            Ok(json!("mixed claude")),
            Err("provider unavailable".into()),
        ]);
        let roles = role_models(&[
            ("claude", None),
            ("gpt", None),
            ("claude-too", None),
            ("unknown", None),
            ("mixed", None),
            ("failed", None),
            ("silent", None),
        ]);
        let output = run_with_roles(
            &host,
            &roles,
            r#"
            const claude = agentStart("a", { role: "claude" });
            await claude.result;
            await agent("b", { role: "gpt" });
            await agent("c", { role: "claude-too" });
            await agent("d", { role: "unknown" });
            await agent("e", { role: "mixed" });
            await agent("f", { role: "mixed" });
            const failed = await parallel([() => agent("g", { role: "failed", identity: true })]);
            let unknownRole = null;
            try { familiesDiffer("claude", "nobody"); }
            catch (error) { unknownRole = `${error.name}: ${error.message}`; }
            return {
                differ: familiesDiffer("claude", "gpt"),
                differEitherWay: familiesDiffer("gpt", "claude"),
                sameFamily: familiesDiffer("claude", "claude-too"),
                unknownFamily: familiesDiffer("claude", "unknown"),
                oneSideFailed: familiesDiffer("claude", "failed"),
                oneSideNeverRan: familiesDiffer("claude", "silent"),
                sharedFamily: familiesDiffer("claude", "mixed"),
                sharedAcrossAList: familiesDiffer(["claude", "gpt"], "claude-too"),
                separateLists: familiesDiffer(["claude", "claude-too"], ["gpt"]),
                emptySide: familiesDiffer("claude", []),
                oneCallEach: familiesDiffer(claude.answeredBy, { model: "sol", family: "gpt" }),
                oneCallSame: familiesDiffer(claude.answeredBy, { model: "haiku", family: "claude" }),
                oneCallFailed: familiesDiffer(claude.answeredBy, failed[0].answeredBy),
                oneCallUnknown: familiesDiffer(claude.answeredBy, { model: "local", family: null }),
                roleAgainstCall: familiesDiffer("gpt", claude.answeredBy),
                unknownRole,
            };
            "#,
        )
        .await
        .expect("comparison run");
        assert_eq!(
            output,
            json!({
                "differ": true,
                "differEitherWay": true,
                "sameFamily": false,
                "unknownFamily": false,
                "oneSideFailed": false,
                "oneSideNeverRan": false,
                "sharedFamily": false,
                "sharedAcrossAList": false,
                "separateLists": true,
                "emptySide": false,
                "oneCallEach": true,
                "oneCallSame": false,
                "oneCallFailed": false,
                "oneCallUnknown": false,
                "roleAgainstCall": true,
                "unknownRole": "InvalidAgentOptionError: no model role 'nobody' applied when this run started",
            })
        );
    }

    /// A call names a role or a model, never both, and the call's own choice
    /// is taken before the header's.
    #[tokio::test(flavor = "current_thread")]
    async fn a_call_names_a_role_or_a_model_and_never_both() {
        let host = answered_by(&[
            ("small", Some("gpt")),
            ("strong", Some("claude")),
            ("other", Some("gemini")),
        ]);
        let output = run_with_roles(
            &host,
            &role_models(&[("cheap", Some("small")), ("reader", Some("strong"))]),
            r#"
            export const defaults = { role: "cheap" };
            const refusals = [];
            for (const options of [
                { role: "reader", model: "other" },
                { role: "reader", model: null },
                { role: "nobody" },
                { role: 7 },
            ]) {
                try { await agent("refused", options); }
                catch (error) { refusals.push(`${error.name}: ${error.message}`); }
            }
            let started = null;
            try { agentStart("refused", { role: "reader", model: "other" }); }
            catch (error) { started = error.name; }
            await agent("the header's role");
            await agent("its own role", { role: "reader" });
            await agent("its own model", { model: "other" });
            return { refusals, started, cheap: roleWork("cheap"), reader: roleWork("reader") };
            "#,
        )
        .await
        .expect("role option run");
        assert_eq!(
            output,
            json!({
                "refusals": [
                    "InvalidAgentOptionError: opts.role and opts.model cannot both be given: work done as role 'reader' runs on that role's model",
                    "InvalidAgentOptionError: opts.role and opts.model cannot both be given: work done as role 'reader' runs on that role's model",
                    "InvalidAgentOptionError: no model role 'nobody' applied when this run started",
                    "InvalidAgentOptionError: no model role '7' applied when this run started",
                ],
                "started": "InvalidAgentOptionError",
                "cheap": {
                    "calls": 1, "answered": 1, "models": ["small"], "families": ["gpt"],
                    "model": "small", "family": "gpt",
                },
                "reader": {
                    "calls": 1, "answered": 1, "models": ["strong"], "families": ["claude"],
                    "model": "strong", "family": "claude",
                },
            })
        );
        let requests = host.agent_requests.lock().unwrap();
        assert_eq!(
            requests
                .iter()
                .map(|request| request.model.as_deref())
                .collect::<Vec<_>>(),
            vec![Some("small"), Some("strong"), Some("other")],
            "a refused call reaches no worker, and a call naming its own model is not the header role's work"
        );
    }

    /// A header that names a role and a model says two things about every
    /// call it fills, so the first such call is refused.
    #[tokio::test(flavor = "current_thread")]
    async fn a_header_naming_a_role_and_a_model_is_refused_at_the_first_call() {
        let host = answered_by(&[]);
        let error = run_with_roles(
            &host,
            &role_models(&[("cheap", Some("small"))]),
            r#"
            export const defaults = { role: "cheap", model: "other" };
            await agent("refused");
            "#,
        )
        .await
        .expect_err("a header naming both must fail the run");
        assert!(
            error
                .to_string()
                .contains("opts.role and opts.model cannot both be given"),
            "unexpected error: {error:?}"
        );
        assert!(host.agent_requests.lock().unwrap().is_empty());
    }

    /// An identified envelope and a started call's handle each say who
    /// answered that one call, and nobody where it did not answer.
    #[tokio::test(flavor = "current_thread")]
    async fn an_envelope_and_a_handle_say_who_answered_their_call() {
        let host = answered_by(&[("opus", Some("claude")), ("sol", Some("gpt"))]);
        host.agent_outputs.lock().unwrap().extend([
            Ok(json!("enveloped")),
            Ok(json!("handled")),
            Err(WorkflowHostError::SchemaExhausted {
                host_reference: None,
                message: "SchemaExhaustedError: no valid object".into(),
            }),
            Err("provider unavailable".into()),
        ]);
        let output = run_with_roles(
            &host,
            &RoleModels::default(),
            r#"
            const envelope = await agent("a", { identity: true, label: "leg" });
            const handle = agentStart("b");
            const pending = handle.answeredBy;
            const bare = await handle.result;
            const exhausted = agentStart("c", { schema: { type: "object" } });
            await exhausted.result;
            const failed = agentStart("d");
            let thrown = null;
            try { await failed.result; } catch (error) { thrown = error.name; }
            return {
                envelope: envelope.answeredBy,
                pending,
                bare,
                handle: handle.answeredBy,
                exhausted: exhausted.answeredBy,
                thrown,
                failed: failed.answeredBy,
            };
            "#,
        )
        .await
        .expect("answered-by run");
        assert_eq!(
            output,
            json!({
                "envelope": {"model": "opus", "family": "claude"},
                "pending": null,
                "bare": "handled",
                "handle": {"model": "sol", "family": "gpt"},
                "exhausted": null,
                "thrown": "AgentCallError",
                "failed": null,
            })
        );
    }

    /// A worker opened as a role's work runs on the role's model, and each
    /// turn sent to it counts as the role's, whichever model answers it.
    #[tokio::test(flavor = "current_thread")]
    async fn a_held_workers_turns_count_as_the_work_of_the_role_it_was_opened_for() {
        let host = answered_by(&[("strong", Some("claude")), ("steady", Some("gpt"))]);
        host.agent_outputs.lock().unwrap().extend([
            Ok(json!("first")),
            Ok(json!("second")),
            Err("provider unavailable".into()),
        ]);
        let output = run_with_roles(
            &host,
            &role_models(&[("builder", Some("strong")), ("verifier", None)]),
            r#"
            export const defaults = { model: "header" };
            const worker = await session({ role: "builder", label: "builder" });
            const unanswered = worker.answeredBy;
            await send(worker, "build");
            const first = worker.answeredBy;
            await send(worker, "mend");
            const second = worker.answeredBy;
            let thrown = null;
            try { await send(worker, "land"); } catch (error) { thrown = error.name; }
            let turnRole = null;
            try { await send(worker, "again", { role: "verifier" }); }
            catch (error) { turnRole = error.message; }
            let both = null;
            try { await session({ role: "builder", model: "other" }); }
            catch (error) { both = error.name; }
            return {
                unanswered, first, second, afterFailure: worker.answeredBy,
                thrown, turnRole, both, builder: roleWork("builder"),
            };
            "#,
        )
        .await
        .expect("held worker role run");
        assert_eq!(
            output,
            json!({
                "unanswered": null,
                "first": {"model": "strong", "family": "claude"},
                "second": {"model": "steady", "family": "gpt"},
                "afterFailure": null,
                "thrown": "AgentCallError",
                "turnRole": "'role' is fixed when a worker is created; open a new worker instead of changing it mid-session",
                "both": "InvalidAgentOptionError",
                "builder": {
                    "calls": 3, "answered": 2,
                    "models": ["strong", "steady"], "families": ["claude", "gpt"],
                    "model": null, "family": null,
                },
            })
        );
        let opened = host.opened_workers.lock().unwrap();
        assert_eq!(opened.len(), 1, "the refused opening reaches no host");
        assert_eq!(opened[0].model.as_deref(), Some("strong"));
        assert_eq!(
            host.agent_requests.lock().unwrap()[0].model.as_deref(),
            Some("strong")
        );
    }

    /// A header's role is the work of the worker a call goes back to as much
    /// as of a new one, so the call is made as the role's and counted as it,
    /// and names no model a second time.
    #[tokio::test(flavor = "current_thread")]
    async fn a_call_that_continues_an_earlier_one_goes_on_with_its_role() {
        for (header, opening, reviewer) in [
            (r#"{ role: "reviewer" }"#, "{}", 2),
            (r#"{ role: "writer" }"#, r#"{ role: "reviewer" }"#, 2),
            // A worker opened on a model of its own is nobody's role.
            (r#"{ role: "reviewer" }"#, r#"{ model: "other" }"#, 0),
        ] {
            let host = answered_by(&[("strong", None), ("strong", None)]);
            let source = format!(
                r#"
                export const defaults = {header};
                const read = agentStart("read", {opening});
                await read.result;
                await agent("read on", {{ session: read.session }});
                return roleWork("reviewer").calls;
                "#
            );
            let models = role_models(&[("reviewer", Some("strong")), ("writer", Some("quick"))]);
            let calls = run_with_roles(&host, &models, &source).await.expect(header);
            assert_eq!(calls, json!(reviewer), "{header} {opening}");
            let requests = host.agent_requests.lock().unwrap();
            assert!(requests[0].model.is_some());
            assert_eq!(requests[1].model, None, "{header} {opening}");
        }
    }

    /// The count is rebuilt from the replies alone, so a run executed again
    /// against the same recorded replies reports the same work.
    #[tokio::test(flavor = "current_thread")]
    async fn a_run_executed_again_against_the_same_replies_reports_the_same_work() {
        const SOURCE: &str = r#"
            await agent("first", { role: "first" });
            await parallel([() => agent("second", { role: "second" })]);
            await agent("third", { role: "second" });
            return {
                first: roleWork("first"),
                second: roleWork("second"),
                differ: familiesDiffer("first", "second"),
            };
        "#;
        let mut outputs = Vec::new();
        for _ in 0..2 {
            let host = answered_by(&[("opus", Some("claude")), ("sol", Some("gpt"))]);
            host.agent_outputs.lock().unwrap().extend([
                Ok(json!("first")),
                Err("provider unavailable".into()),
                Ok(json!("third")),
            ]);
            outputs.push(
                run_with_roles(
                    &host,
                    &role_models(&[("first", None), ("second", None)]),
                    SOURCE,
                )
                .await
                .expect("role work run"),
            );
        }
        assert_eq!(outputs[0], outputs[1]);
        assert_eq!(
            outputs[0],
            json!({
                "first": {
                    "calls": 1, "answered": 1, "models": ["opus"], "families": ["claude"],
                    "model": "opus", "family": "claude",
                },
                "second": {
                    "calls": 2, "answered": 1, "models": ["sol"], "families": ["gpt"],
                    "model": "sol", "family": "gpt",
                },
                "differ": true,
            })
        );
    }

    /// A word is a family only where the host gives that name to one.
    #[tokio::test(flavor = "current_thread")]
    async fn a_word_is_a_family_only_where_the_host_names_one_so() {
        let output = run_with_roles(
            &answered_by(&[]),
            &role_models(&[]),
            r#"return ["claude", "gpt", "gemini", "unknown", "Claude", "", null, 7].map(isModelFamily);"#,
        )
        .await
        .expect("family word run");
        assert_eq!(
            output,
            json!([true, true, true, false, false, false, false, false])
        );
    }

    /// With no host there is no agent to call, and the script still reads its
    /// roles; the door calls are counted through is not left in its reach.
    #[tokio::test(flavor = "current_thread")]
    async fn a_script_with_no_host_reads_its_roles_and_holds_no_way_to_count() {
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_with_models(
                r#"return { work: roleWork("reader"), door: typeof globalThis.__swageRoleWork };"#,
                "null",
                CancellationToken::new(),
                None,
                ScriptCapabilities::default(),
                &role_models(&[("reader", None)]),
            )
            .await
            .expect("unhosted run");
        assert_eq!(
            serde_json::from_str::<Value>(&output).unwrap(),
            json!({
                "work": {
                    "calls": 0, "answered": 0, "models": [], "families": [],
                    "model": null, "family": null,
                },
                "door": "undefined",
            })
        );
    }

    type AnsweringModel = (Option<String>, Option<String>);
    type CallScript<T> = Box<dyn Fn(&AgentCallRequest) -> T + Send + Sync>;

    /// What a test's script says of one call: its reply, and the model and
    /// family recorded as answering it. A part left out is taken from the
    /// host's lists as usual.
    #[derive(Default)]
    struct Scripted {
        output: Option<Result<Value, WorkflowHostError>>,
        answered_by: Option<AnsweringModel>,
    }

    /// The model and family that answer each call asking for the model
    /// keyed: `(Some("opus-key"), "opus", Some("claude"))` has a call for
    /// `opus-key` answered by `opus`, of the Claude family, and a `None` key
    /// is a call naming no model.
    type StandIns<'a> = &'a [(Option<&'a str>, &'a str, Option<&'a str>)];

    fn stood_in_for(stand_ins: StandIns<'_>) -> CallScript<Option<AnsweringModel>> {
        let stand_ins: BTreeMap<Option<String>, AnsweringModel> = stand_ins
            .iter()
            .map(|(asked_for, model, family)| {
                (
                    asked_for.map(str::to_owned),
                    (Some((*model).to_owned()), family.map(str::to_owned)),
                )
            })
            .collect();
        Box::new(move |request: &AgentCallRequest| stand_ins.get(&request.model).cloned())
    }

    struct SurfaceHost {
        legacy_until_event: bool,
        agent_requests: Mutex<Vec<AgentCallRequest>>,
        resolved_working_directories: Mutex<Vec<Option<String>>>,
        placement_requests: Mutex<
            Vec<(
                Option<String>,
                Option<swage_protocol::client::workflow::WorkerIsolation>,
            )>,
        >,
        agent_outputs: Mutex<VecDeque<Result<Value, WorkflowHostError>>>,
        /// The model and family recorded as answering each call that
        /// answers, in the order those calls settle. A call past the end of
        /// the list is answered by a model the host cannot name.
        answerers: Mutex<VecDeque<AnsweringModel>>,
        /// What a test says of a call by reading its request, ahead of the
        /// two lists above. It lets calls made side by side be answered by
        /// what they asked for, whichever reaches the host first.
        script: Option<CallScript<Scripted>>,
        workflow_calls: Mutex<Vec<WorkflowCallRequest>>,
        workflow_output: Value,
        timer_calls: Mutex<Vec<u64>>,
        timer_settles: bool,
        agent_delay_ms: u64,
        event_posts: Mutex<Vec<RunEventPost>>,
        awaited_events: Mutex<Vec<AwaitEventRequest>>,
        event_answers: Mutex<VecDeque<Value>>,
        gate_requests: Mutex<Vec<GateRequest>>,
        gate_verdict: Value,
        hold_requests: Mutex<Vec<HoldRequest>>,
        hold_verdict: String,
        event_deliveries: Mutex<Vec<EventDelivery>>,
        budget_snapshot: Value,
        opened_workers: Mutex<Vec<HeldWorkerOpen>>,
        closed_workers: Mutex<Vec<uuid::Uuid>>,
        staleness_reading: Value,
        captured_sources: Value,
    }

    impl SurfaceHost {
        fn new() -> Self {
            Self {
                legacy_until_event: false,
                agent_requests: Mutex::new(Vec::new()),
                resolved_working_directories: Mutex::new(Vec::new()),
                placement_requests: Mutex::new(Vec::new()),
                agent_outputs: Mutex::new(VecDeque::new()),
                answerers: Mutex::new(VecDeque::new()),
                script: None,
                workflow_calls: Mutex::new(Vec::new()),
                workflow_output: Value::Null,
                timer_calls: Mutex::new(Vec::new()),
                timer_settles: true,
                agent_delay_ms: 0,
                event_posts: Mutex::new(Vec::new()),
                awaited_events: Mutex::new(Vec::new()),
                event_answers: Mutex::new(VecDeque::new()),
                gate_requests: Mutex::new(Vec::new()),
                gate_verdict: Value::Null,
                hold_requests: Mutex::new(Vec::new()),
                hold_verdict: "ship".into(),
                event_deliveries: Mutex::new(Vec::new()),
                budget_snapshot: json!({
                    "spent": 0,
                    "remaining": null,
                    "working_remaining": null,
                    "closing_remaining": null,
                    "winding_down": false,
                }),
                opened_workers: Mutex::new(Vec::new()),
                closed_workers: Mutex::new(Vec::new()),
                staleness_reading: json!({
                    "stale": false,
                    "idle_ms": 0,
                    "threshold_ms": null,
                    "route": null,
                }),
                captured_sources: json!({"sources": []}),
            }
        }
    }

    #[async_trait]
    impl WorkflowHost for SurfaceHost {
        fn replaying_legacy_worker_options(&self) -> bool {
            self.legacy_until_event && self.awaited_events.lock().expect("awaits").is_empty()
        }

        async fn run_agent_call(
            &self,
            request: AgentCallRequest,
            resolved_placement: Option<crate::host::ResolvedWorkerPlacement>,
            _: CancellationToken,
        ) -> Result<AgentCallResult, WorkflowHostError> {
            let scripted = self
                .script
                .as_ref()
                .map(|script| script(&request))
                .unwrap_or_default();
            self.agent_requests.lock().expect("requests").push(request);
            let working_directory = resolved_placement
                .as_ref()
                .map(|placement| placement.path.clone());
            self.resolved_working_directories
                .lock()
                .expect("resolved paths")
                .push(working_directory.clone());
            if self.agent_delay_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(self.agent_delay_ms)).await;
            }
            let output = match scripted.output {
                Some(output) => output,
                None => self
                    .agent_outputs
                    .lock()
                    .expect("outputs")
                    .pop_front()
                    .unwrap_or(Ok(json!("ok"))),
            }?;
            let (served_model, served_family) = match scripted.answered_by {
                Some(answerer) => answerer,
                None => self
                    .answerers
                    .lock()
                    .expect("answerers")
                    .pop_front()
                    .unwrap_or_default(),
            };
            Ok(AgentCallResult {
                output,
                usage: WorkflowCallUsage::Known {
                    input_tokens: 1,
                    output_tokens: 1,
                },
                working_directory,
                served_model,
                served_family,
                provider_route: None,
                session_id: Some(uuid::Uuid::from_u128(0xA)),
                thread_id: Some(uuid::Uuid::from_u128(0xB)),
                turn_id: None,
                worktree: None,
            })
        }

        async fn resolve_worker_placement(
            &self,
            request: &AgentCallRequest,
            _: CancellationToken,
        ) -> Result<Option<crate::host::ResolvedWorkerPlacement>, String> {
            let worker_number = self.placement_requests.lock().expect("placements").len();
            self.placement_requests
                .lock()
                .expect("placements")
                .push((request.cwd.clone(), request.isolation));
            Ok(match request.isolation {
                Some(_) => Some(crate::host::ResolvedWorkerPlacement {
                    path: format!("/runtime/worktrees/worker-{worker_number}"),
                    can_write: true,
                    authority_path: request.cwd.clone().unwrap_or_default(),
                    authority_context_id: uuid::Uuid::nil(),
                    worktree_seq: None,
                    worktree_base_commit: None,
                }),
                None => request
                    .cwd
                    .clone()
                    .map(|path| crate::host::ResolvedWorkerPlacement {
                        authority_path: path.clone(),
                        path,
                        can_write: true,
                        authority_context_id: uuid::Uuid::nil(),
                        worktree_seq: None,
                        worktree_base_commit: None,
                    }),
            })
        }

        async fn deliver(
            &self,
            _: EffectPayload,
            _: CancellationToken,
        ) -> Result<EffectReceipt, String> {
            Err("unused".into())
        }

        async fn run_workflow_call(
            &self,
            request: WorkflowCallRequest,
            _: CancellationToken,
        ) -> Result<Value, String> {
            self.workflow_calls.lock().expect("calls").push(request);
            Ok(self.workflow_output.clone())
        }

        async fn timer(&self, ms: u64, _: u64, _: CancellationToken) -> Result<Value, String> {
            self.timer_calls.lock().expect("timers").push(ms);
            if self.timer_settles {
                tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
                Ok(json!({"fired": true}))
            } else {
                std::future::pending::<()>().await;
                unreachable!("pending timer never settles")
            }
        }

        async fn confirm_timer(&self, _: u64) -> Result<(), String> {
            Ok(())
        }

        async fn post_run_event(
            &self,
            event: RunEventPost,
            _: CancellationToken,
        ) -> Result<Value, String> {
            let mut posts = self.event_posts.lock().expect("posts");
            posts.push(event.clone());
            Ok(json!({"seq": posts.len(), "kind": event.kind, "payload": event.payload}))
        }

        async fn await_run_event(
            &self,
            request: AwaitEventRequest,
            _: CancellationToken,
        ) -> Result<Value, String> {
            self.awaited_events.lock().expect("awaits").push(request);
            Ok(self.event_answers.lock().unwrap().pop_front().unwrap_or_else(||
                json!({"seq": 4, "kind": "operator.decision", "payload": {"verdict": "accept"}})))
        }

        async fn raise_hold(
            &self,
            request: HoldRequest,
            _: CancellationToken,
        ) -> Result<Value, String> {
            request.validated_verdicts()?;
            self.hold_requests.lock().expect("holds").push(request);
            Ok(json!({
                "hold_id": "00000000-0000-0000-0000-0000000000aa",
                "verdict": self.hold_verdict,
                "answered_by": {"surface": "agent", "agent_id": "reviewer"},
            }))
        }

        async fn evaluate_wake_gate(
            &self,
            request: GateRequest,
            _: CancellationToken,
        ) -> Result<Value, String> {
            self.gate_requests.lock().expect("gates").push(request);
            Ok(self.gate_verdict.clone())
        }

        async fn deliver_run_events(
            &self,
            selection: EventDelivery,
            _: CancellationToken,
        ) -> Result<Value, String> {
            self.event_deliveries
                .lock()
                .expect("deliveries")
                .push(selection);
            Ok(json!({"delivered": 1}))
        }

        async fn budget_snapshot(&self, _: CancellationToken) -> Result<Value, String> {
            Ok(self.budget_snapshot.clone())
        }

        async fn open_held_worker(
            &self,
            worker: HeldWorkerOpen,
            _: CancellationToken,
        ) -> Result<Value, String> {
            let mut opened = self.opened_workers.lock().expect("opened");
            opened.push(worker);
            Ok(json!({"worker_id": uuid::Uuid::from_u128(opened.len() as u128)}))
        }

        async fn close_held_worker(
            &self,
            worker_id: uuid::Uuid,
            _: CancellationToken,
        ) -> Result<Value, String> {
            self.closed_workers.lock().expect("closed").push(worker_id);
            Ok(json!({"worker_id": worker_id, "closed_by": "script"}))
        }

        async fn held_worker_staleness(
            &self,
            _worker_id: uuid::Uuid,
            _: CancellationToken,
        ) -> Result<Value, String> {
            Ok(self.staleness_reading.clone())
        }

        async fn captured_sources(&self, _: CancellationToken) -> Result<Value, String> {
            Ok(self.captured_sources.clone())
        }
    }

    async fn replay_until_event(source: &str) -> (Value, Vec<AgentCallRequest>) {
        let host = Arc::new(SurfaceHost {
            legacy_until_event: true,
            ..SurfaceHost::new()
        });
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                source,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("script replays and continues");
        let requests = std::mem::take(&mut *host.agent_requests.lock().unwrap());
        (serde_json::from_str(&output).unwrap(), requests)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_run_before_role_work_replays_the_original_refusals_on_all_routes() {
        let host = Arc::new(SurfaceHost {
            legacy_until_event: true,
            ..SurfaceHost::new()
        });
        let models = RoleModels {
            predates_role_work: true,
            ..role_models(&[("reader", Some("strong"))])
        };
        let result = run_with_roles(
            &host,
            &models,
            r#"
            const w = await session({role: undefined});
            const helpers = () => [typeof roleWork, typeof familiesDiffer, typeof isModelFamily];
            const before = helpers();
            const refusals = [];
            for (const role of [null, "reader"]) {
                const options = {role};
                for (const call of [
                    () => session(options),
                    () => send(w, "try", options),
                    () => agent("try", options),
                    () => agentStart("try", options).result
                ]) {
                    try { await call(); }
                    catch (e) { refusals.push(e.name + ": " + e.message); }
                }
            }
            await agent(refusals.join("|"));
            await awaitEvent({kinds: ["operator.continue"]});
            const next = await session({role: "reader"});
            await send(next, "fresh");
            return [before, helpers(), roleWork("reader").calls];
            "#,
        )
        .await
        .unwrap();
        let refusals = [
            "HeldWorkerError: unknown session() option 'role'",
            "HeldWorkerError: unknown send() option 'role'",
            "UnknownAgentOptionError: unknown agent() option 'role'",
            "UnknownAgentOptionError: unknown agent() option 'role'",
        ];
        let requests = host.agent_requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].prompt, refusals.repeat(2).join("|"));
        assert_eq!(host.opened_workers.lock().unwrap().len(), 2);
        assert_eq!(requests[1].model.as_deref(), Some("strong"));
        assert_eq!(
            result,
            json!([vec!["undefined"; 3], vec!["function"; 3], 1])
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn replay_preserves_the_worker_handle_and_identified_answer_fields_of_each_release() {
        for predates_role_work in [true, false] {
            let host = Arc::new(SurfaceHost {
                legacy_until_event: true,
                ..SurfaceHost::new()
            });
            host.agent_outputs.lock().unwrap().extend([
                Ok(json!({"answeredBy": "user data"})),
                Err(WorkflowHostError::SchemaExhausted {
                    host_reference: None,
                    message: "no valid object".into(),
                }),
                Err("unavailable".into()),
                Ok(json!("")),
            ]);
            let models = RoleModels {
                predates_role_work,
                ..Default::default()
            };
            let result = run_with_roles(
                &host,
                &models,
                r#"
                const w = await session();
                const h = agentStart("read", {identity: true});
                const pending = JSON.stringify(h);
                const answer = await h.result;
                const empty = await agent("empty", {identity: true, schema: {type: "object"}});
                const [failed] = await parallel([() => agent("failed", {identity: true})]);
                const [blank] = await pipeline([0], () => agent("blank", {identity: true}));
                await agent(JSON.stringify([w, JSON.parse(pending), h, answer, empty, failed, blank]));
                await awaitEvent({kinds: ["operator.continue"]});
                const fresh = agentStart("fresh", {identity: true});
                const value = await fresh.result;
                return [fresh, value, await session()];
                "#,
            )
            .await
            .unwrap();
            let requests = host.agent_requests.lock().unwrap();
            let saved: Vec<Value> = serde_json::from_str(&requests[4].prompt).unwrap();
            for item in &saved {
                assert_eq!(
                    item.get("answeredBy").is_none(),
                    predates_role_work,
                    "{item}"
                );
            }
            assert_eq!(saved[3]["output"]["answeredBy"], "user data");
            for item in &saved[4..] {
                assert!(item["failure"]["message"].is_string());
            }
            for item in result.as_array().unwrap() {
                assert!(item.get("answeredBy").is_some(), "{item}");
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn caught_worker_refusals_reproduce_the_recorded_agent_inputs() {
        let (result, requests) = replay_until_event(
            r#"
            const w = await session();
            for (const key of ["variables", "elements", "assembly"]) {
                try { await send(w, "try", {[key]: null}); }
                catch (e) { await agent(e.name + ": " + e.message); }
                try { await session({unknown: true, [key]: null}); }
                catch (e) { await agent(e.message); }
            }
            try { await send(null, 4); } catch (e) { await agent(e.name); }
            try { await send(w, "try", null); } catch (e) { await agent(e.name); }
            await send(w, "empty options", []);
            await awaitEvent({kinds: ["operator.continue"]});
            try { await send(w, "now", {variables: null}); }
            catch (e) { return e.message; }
            "#,
        )
        .await;
        assert_eq!(
            requests.iter().map(|r| &r.prompt).collect::<Vec<_>>(),
            [
                "HeldWorkerError: unknown send() option 'variables'",
                "unknown session() option 'unknown'",
                "HeldWorkerError: unknown send() option 'elements'",
                "unknown session() option 'unknown'",
                "HeldWorkerError: unknown send() option 'assembly'",
                "unknown session() option 'unknown'",
                "HeldWorkerError",
                "TypeError",
                "empty options",
            ]
        );
        assert!(result.as_str().unwrap().contains("fixed"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn replay_keeps_the_released_creation_view_and_the_private_briefing() {
        let (result, requests) = replay_until_event(
            r#"
            export const defaults = {
                variables: {owner: "Ada"}, elements: ["owner"], assembly: "focused"
            };
            const w = await session({model: "pinned"});
            const saved = w.creation;
            await agent(JSON.stringify(w.creation), {variables: null, elements: null, assembly: null});
            const same = saved === w.creation;
            await awaitEvent({kinds: ["operator.continue"]});
            saved.model = "other";
            w.creation.variables.owner = "Ben";
            await send(w, "fresh");
            return same;
            "#,
        )
        .await;
        assert_eq!(requests[0].prompt, r#"{"model":"pinned"}"#);
        assert_eq!(result, json!(true));
        let fresh = &requests[1];
        assert_eq!(fresh.model.as_deref(), Some("pinned"));
        assert_eq!(fresh.variables.as_ref().unwrap()["owner"], "Ada");
        assert_eq!(fresh.elements.as_ref().unwrap(), &["owner"]);
        assert_eq!(fresh.assembly.as_deref(), Some("focused"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn replay_rebuilds_direct_turns_without_changing_the_recorded_worker_view() {
        let (result, requests) = replay_until_event(
            r#"
            const w = await session({model: "pinned"});
            const first = agentStart("first", {worker: w.workerId, model: w.creation.model});
            const busy = w.busy;
            await first.result;
            await agent("second", {session: first.session});
            const before = [busy, w.turns, w.session, w.answeredBy];
            await awaitEvent({kinds: ["operator.continue"]});
            await send(w, "third");
            const next = agentStart("fourth", {session: first.session});
            const during = w.busy;
            let refused = false;
            try { await close(w); } catch (e) { refused = true; }
            await next.result;
            await close(w);
            let closed = false;
            try { await agent("after close", {session: first.session}); }
            catch (e) { closed = true; }
            return [before, during, refused, closed, w.turns];
            "#,
        )
        .await;
        assert_eq!(result, json!([[false, 0, null, null], true, true, true, 4]));
        assert_eq!(requests.len(), 4);
        let saved = requests[1].session.as_ref().expect("saved session");
        for request in &requests[2..] {
            assert_eq!(request.worker, Some(uuid::Uuid::from_u128(1)));
            assert_eq!(request.session.as_ref(), Some(saved));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_worker_closed_before_the_wait_stays_closed_by_its_saved_session() {
        let (result, requests) = replay_until_event(
            r#"
            const w = await session();
            const h = agentStart("first", {worker: w.workerId});
            await h.result;
            await close(w);
            await awaitEvent({kinds: ["operator.continue"]});
            try { await agentStart("again", {session: h.session}).result; }
            catch (e) { return e.name; }
            "#,
        )
        .await;
        assert_eq!(result, json!("HeldWorkerError"));
        assert_eq!(requests.len(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn saved_session_spellings_share_the_worker_before_and_after_close() {
        let (result, requests) = replay_until_event(
            r#"
            export const defaults = {variables: {owner: "Ada"}};
            const w = await session({model: "pinned"});
            const compact = w.workerId.replaceAll("-", "");
            let oldRefusal;
            try { await send({workerId: compact}, "try"); }
            catch (e) { oldRefusal = e.name; }
            const h = agentStart("first", {worker: compact, model: "pinned", variables: null});
            await h.result;
            await awaitEvent({kinds: ["operator.continue"]});
            const id = h.session.session_id;
            const aliases = [id.toUpperCase(), id.replaceAll("-", ""), "{" + id + "}", "urn:uuid:" + id]
                .map(session_id => ({...h.session, session_id}));
            const next = agentStart("second", {session: aliases[0]});
            const busy = w.busy;
            let during;
            try { await close(w); } catch (e) { during = e.name; }
            await next.result;
            await agent("third", {worker: "urn:uuid:" + w.workerId});
            await close(w);
            const refused = [];
            for (const session of aliases) {
                try { await agent("after close", {session}); }
                catch (e) { refused.push(e.name); }
            }
            return [oldRefusal, busy, during, w.turns, refused];
            "#,
        )
        .await;
        assert_eq!(
            result,
            json!([
                "HeldWorkerError",
                true,
                "HeldWorkerError",
                3,
                vec!["HeldWorkerError"; 4]
            ])
        );
        assert_eq!(requests.len(), 3);
        for request in &requests[1..] {
            assert_eq!(request.worker, requests[0].worker);
            assert_eq!(
                request.session.as_ref().unwrap().session_id,
                uuid::Uuid::from_u128(0xA)
            );
            assert_eq!(request.variables.as_ref().unwrap()["owner"], "Ada");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_fresh_worker_and_its_saved_session_accept_the_same_uuid_spellings_as_dispatch() {
        let (result, requests) = replay_until_event(
            r#"
            await awaitEvent({kinds: ["operator.continue"]});
            const w = await session({variables: {owner: "Ada"}});
            const h = agentStart("first", {worker: w.workerId});
            await h.result;
            const sessionRef = {
                session_id: h.session.session_id.toUpperCase(),
                thread_id: h.session.thread_id.toUpperCase(),
            };
            const alias = {workerId: "{" + w.workerId + "}"};
            let changed, closed;
            try { await agent("change", {session: sessionRef, variables: {owner: "Eve"}}); }
            catch (e) { changed = e.name; }
            await send(alias, "second");
            await close(alias);
            try { await agentStart("after close", {session: sessionRef}).result; }
            catch (e) { closed = e.name; }
            return [changed, closed, w.closed, w.turns];
            "#,
        )
        .await;
        assert_eq!(
            result,
            json!(["HeldWorkerError", "HeldWorkerError", true, 2])
        );
        assert_eq!(requests.len(), 2);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_ordinary_continuation_keeps_the_opening_skills_with_a_compact_session_id() {
        let (_, requests) = replay_until_event(
            r#"
            export const defaults = {skills: ["default"]};
            const h = agentStart("first", {skills: ["chosen"]});
            await h.result;
            await awaitEvent({kinds: ["operator.continue"]});
            const session = {...h.session, session_id: h.session.session_id.replaceAll("-", "")};
            return await agent("again", {session});
            "#,
        )
        .await;
        assert_eq!(requests[1].skills.as_ref().unwrap(), &["chosen"]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn budget_surface_exposes_wind_down_state_and_named_signal() {
        let host = Arc::new(SurfaceHost {
            budget_snapshot: json!({
                "spent": 8,
                "remaining": 4,
                "working_remaining": 0,
                "closing_remaining": 4,
                "winding_down": true,
            }),
            ..SurfaceHost::new()
        });
        host.agent_outputs.lock().unwrap().extend([Err(
            "BudgetWindDownError: working token allowance exhausted".into(),
        )]);
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"
                const snapshot = await budgetSnapshot();
                let errorName = null;
                try { await agent("ordinary work", {agent: "lead"}); }
                catch (error) { errorName = error.name; }
                return {snapshot, errorName};
                "#,
                "null",
                CancellationToken::new(),
                Some(host as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("wind-down observable");
        assert_eq!(
            serde_json::from_str::<Value>(&output).unwrap(),
            json!({
                "snapshot": {
                    "spent": 8,
                    "remaining": 4,
                    "working_remaining": 0,
                    "closing_remaining": 4,
                    "winding_down": true,
                },
                "errorName": "BudgetWindDownError",
            })
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn held_worker_turns_carry_the_creation_options_and_the_session() {
        let host = Arc::new(SurfaceHost::new());
        host.agent_outputs
            .lock()
            .unwrap()
            .extend([Ok(json!("first")), Ok(json!("second"))]);
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"
                const worker = await session({
                    agent: "reviewer",
                    model: "strong",
                    fallbackModel: "steady",
                    effort: "high",
                    cwd: "/repo",
                    isolation: "worktree",
                });
                const first = await send(worker, "read the diff");
                const second = await send(worker, "now judge it", {schema: {type: "string"}});
                await close(worker);
                return {
                    first,
                    second,
                    fallback: worker.creation.fallback_model,
                    turns: worker.turns,
                    closed: worker.closed,
                };
                "#,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("held worker script runs");
        assert_eq!(
            serde_json::from_str::<Value>(&output).unwrap(),
            json!({
                "first": "first",
                "second": "second",
                "fallback": "steady",
                "turns": 2,
                "closed": true,
            })
        );

        let opened = host.opened_workers.lock().unwrap();
        assert_eq!(opened.len(), 1, "one worker opened");
        assert_eq!(opened[0].agent.as_deref(), Some("reviewer"));
        assert_eq!(opened[0].model.as_deref(), Some("strong"));

        let requests = host.agent_requests.lock().unwrap();
        assert_eq!(requests.len(), 2, "two turns dispatched");
        let worker_id = uuid::Uuid::from_u128(1);
        for request in requests.iter() {
            assert_eq!(request.agent.as_deref(), Some("reviewer"));
            assert_eq!(
                request.worker,
                Some(worker_id),
                "every turn names the worker it belongs to"
            );
        }
        assert!(
            requests[0].session.is_none(),
            "the first turn opens the session"
        );
        assert_eq!(requests[0].model.as_deref(), Some("strong"));
        assert_eq!(requests[0].cwd.as_deref(), Some("/repo"));
        assert_eq!(requests[0].fallback_model.as_deref(), Some("steady"));
        assert_eq!(
            requests[0].isolation,
            Some(swage_protocol::client::workflow::WorkerIsolation::Worktree)
        );
        assert_eq!(
            requests[1].session.as_ref().map(|s| s.session_id),
            Some(uuid::Uuid::from_u128(0xA)),
            "the second turn continues the first turn's session"
        );
        assert_eq!(
            requests[1].model, None,
            "the continuation uses the model persisted with its session"
        );
        assert_eq!(
            requests[1].cwd, None,
            "a continuation inherits the worker's resolved directory"
        );
        assert_eq!(
            requests[1].fallback_model, None,
            "the creation-time fallback is not re-declared on continuation"
        );
        assert_eq!(
            requests[1].isolation, None,
            "a continuation does not request a fresh isolated placement"
        );
        assert!(
            requests[1].schema.is_some(),
            "a per-turn schema reaches the dispatch"
        );
        assert_eq!(host.closed_workers.lock().unwrap().as_slice(), &[worker_id]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn held_worker_turns_take_their_own_label_without_touching_the_envelope() {
        let host = Arc::new(SurfaceHost::new());
        host.agent_outputs
            .lock()
            .unwrap()
            .extend([Ok(json!("restated")), Ok(json!("built"))]);
        WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"
                const builder = await session({ label: "builder", model: "careful" });
                await send(builder, "restate", { label: "restate:0" });
                await send(builder, "build", { label: "build", timeoutMs: 60000 });
                await close(builder);
                return null;
                "#,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("per-turn labels are turn options, not envelope changes");

        let requests = host.agent_requests.lock().unwrap();
        assert_eq!(requests[0].label.as_deref(), Some("restate:0"));
        assert_eq!(requests[1].label.as_deref(), Some("build"));
        assert_eq!(requests[1].timeout_ms, Some(60_000));
        assert_eq!(requests[0].model.as_deref(), Some("careful"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn held_worker_refuses_mid_session_escalation_and_use_after_close() {
        let host = Arc::new(SurfaceHost::new());
        host.agent_outputs.lock().unwrap().extend([Ok(json!("ok"))]);
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"
                const worker = await session({agent: "reviewer", model: "cheap"});
                await send(worker, "first");
                let escalation = null;
                try { await send(worker, "again", {model: "strong"}); }
                catch (error) { escalation = error.name; }
                let effort = null;
                try { await send(worker, "again", {effort: "high"}); }
                catch (error) { effort = error.name; }
                await close(worker);
                let afterClose = null;
                try { await send(worker, "one more"); }
                catch (error) { afterClose = error.name; }
                return {escalation, effort, afterClose};
                "#,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("refusal script runs");
        assert_eq!(
            serde_json::from_str::<Value>(&output).unwrap(),
            json!({
                "escalation": "HeldWorkerError",
                "effort": "HeldWorkerError",
                "afterClose": "HeldWorkerError",
            })
        );
        assert_eq!(
            host.agent_requests.lock().unwrap().len(),
            1,
            "a refused turn never reaches the host"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn held_worker_refuses_a_concurrent_turn_through_an_alias_handle() {
        let host = Arc::new(SurfaceHost {
            agent_delay_ms: 50,
            ..SurfaceHost::new()
        });
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"
                const worker = await session({agent: "reviewer"});
                const alias = {...worker};
                const first = send(worker, "first");
                await Promise.resolve();
                let concurrent = null;
                try { await send(alias, "overlap"); }
                catch (error) { concurrent = error.name; }
                await first;
                await send(alias, "follow-up");
                await close(alias);
                let afterClose = null;
                try { await send(worker, "after close"); }
                catch (error) { afterClose = error.name; }
                await close(worker);
                return {concurrent, afterClose};
                "#,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("concurrent refusal is catchable");

        assert_eq!(
            serde_json::from_str::<Value>(&output).unwrap(),
            json!({
                "concurrent": "HeldWorkerError",
                "afterClose": "HeldWorkerError",
            })
        );
        assert_eq!(
            host.agent_requests.lock().unwrap().len(),
            2,
            "only the first and sequential follow-up turns reach the host"
        );
        assert!(
            host.agent_requests.lock().unwrap()[1].session.is_some(),
            "the alias continues the centrally held session"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn held_worker_staleness_reports_the_recorded_route_reading() {
        let host = Arc::new(SurfaceHost {
            staleness_reading: json!({
                "stale": true,
                "idle_ms": 900_000,
                "threshold_ms": 600_000,
                "route": {"provider_id": "proxy", "endpoint": "relay", "model": "strong"},
            }),
            ..SurfaceHost::new()
        });
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"
                const worker = await session({agent: "reviewer", model: "strong"});
                return await staleness(worker);
                "#,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("staleness script runs");
        assert_eq!(
            serde_json::from_str::<Value>(&output).unwrap(),
            json!({
                "stale": true,
                "idleMs": 900_000,
                "thresholdMs": 600_000,
                "route": {"provider_id": "proxy", "endpoint": "relay", "model": "strong"},
            })
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn held_worker_open_ignores_turn_only_script_defaults() {
        let host = Arc::new(SurfaceHost::new());
        host.agent_outputs
            .lock()
            .unwrap()
            .push_back(Ok(json!("done")));
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"
                export const defaults = { agent: "reviewer", maxAttempts: 7 };
                const worker = await session();
                const result = await send(worker, "work");
                await close(worker);
                return result;
                "#,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("turn-only defaults do not make session() reject the workflow");
        assert_eq!(
            serde_json::from_str::<Value>(&output).unwrap(),
            json!("done")
        );
        assert_eq!(
            host.opened_workers.lock().unwrap()[0].agent.as_deref(),
            Some("reviewer")
        );
        assert_eq!(host.agent_requests.lock().unwrap()[0].max_attempts, 7);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn hold_carries_the_decision_to_the_host_and_returns_its_verdict() {
        let host = Arc::new(SurfaceHost::new());
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"const decision = await hold({
                    content: "Ship the release?",
                    verdicts: ["ship", "hold"],
                });
                return decision.verdict;
                "#,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("held run");
        assert_eq!(output, "\"ship\"");
        let requests = host.hold_requests.lock().unwrap();
        assert_eq!(requests[0].content, "Ship the release?");
        assert_eq!(requests[0].verdicts, vec!["ship", "hold"]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_hold_without_two_distinct_verdicts_never_reaches_a_decider() {
        let host = Arc::new(SurfaceHost::new());
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"try {
                    await hold({ content: "Ship it?", verdicts: ["ship", " ship "] });
                    return "raised";
                } catch (error) {
                    return String(error.message ?? error);
                }
                "#,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("refused run");
        let message = output;
        assert!(
            message.contains("two"),
            "a decision with one answer is not a decision: {message}"
        );
        assert!(
            host.hold_requests.lock().unwrap().is_empty(),
            "the refusal happens before any decider sees it"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn defaults_header_fills_unset_options_and_call_sites_override() {
        let host = Arc::new(SurfaceHost::new());
        host.agent_outputs
            .lock()
            .unwrap()
            .extend([Ok(json!("a")), Ok(json!("b"))]);
        WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"export const defaults = { agent: "worker", model: "cheap" };
                await agent("first");
                await agent("second", { model: "strong", label: undefined });
                return null;
                "#,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("defaults run");
        let requests = host.agent_requests.lock().unwrap();
        assert_eq!(requests[0].agent.as_deref(), Some("worker"));
        assert_eq!(requests[0].model.as_deref(), Some("cheap"));
        assert_eq!(requests[1].model.as_deref(), Some("strong"));
        // An explicit `undefined` must fall back, not erase the default.
        assert_eq!(requests[1].agent.as_deref(), Some("worker"));
    }

    const DECISION_PIPELINES: [&str; 3] = [
        include_str!("../../../shipped/skills/assembly/workflows/build-verify.js"),
        include_str!("../../../shipped/skills/assembly/workflows/docs-update.js"),
        include_str!("../../../shipped/skills/assembly/workflows/estate-unit.js"),
    ];

    async fn run_pipeline_decisions(
        source: &str,
        decisions: Vec<Value>,
        repair: bool,
    ) -> (Value, Arc<SurfaceHost>) {
        run_pipeline_decisions_answered(source, decisions, repair, &[]).await
    }

    /// As `run_pipeline_decisions`, with the model and family the host
    /// records as answering each worker turn, in the order the turns are
    /// taken.
    async fn run_pipeline_decisions_answered(
        source: &str,
        decisions: Vec<Value>,
        repair: bool,
        answerers: &[(&str, Option<&str>)],
    ) -> (Value, Arc<SurfaceHost>) {
        let host = answered_by(answerers);
        let verdict = json!({
            "examined": "fixture implementation and tests",
            "findings": [{"severity": "severe", "unresolved_prior": true, "description": "unfixed defect"}],
            "rejected_concerns": [], "confidence": "high", "confidence_why": "deterministic witness",
        });
        host.agent_outputs.lock().unwrap().extend([
            Ok(json!({"admission": "ok", "restatement": "fixture", "approach": "fixture", "journeys": "fixture", "disputes": ""})),
            Ok(json!("built")), Ok(verdict.clone()),
            Ok(json!({"summary": "attempted repair", "head_commit": "fixture", "blocked": []})),
            Ok(verdict.clone()),
        ]);
        if repair {
            host.agent_outputs
                .lock()
                .unwrap()
                .extend([Ok(json!("directed repair")), Ok(verdict)]);
        }
        host.agent_outputs
            .lock()
            .unwrap()
            .push_back(Ok(json!({"landed": true, "detail": "stub landing"})));
        host.event_answers
            .lock()
            .unwrap()
            .push_back(json!({"payload": {"nonce": "restate-1", "verdict": "accept"}}));
        for decision in decisions {
            host.event_answers
                .lock()
                .unwrap()
                .push_back(json!({"payload": decision}));
        }
        let output = WorkflowEngine::new(EngineLimits::default()).execute_with_models(
            source,
            r#"{"briefPath":"brief.md","worktree":".","commissionPath":"commission.md",
                "spinePath":"spine.md","verificationPath":"verification.md","unitDir":"unit",
                "mergePolicy":"direct-merge","annexeConfigPath":"config.toml","proofMode":"mutation"}"#,
            CancellationToken::new(), Some(Arc::clone(&host) as Arc<dyn WorkflowHost>), ScriptCapabilities::default(),
                &role_models(&[
                    ("builder", Some("builder")), ("writer", Some("writer")),
                    ("verifier", Some("verifier")), ("landing", Some("land")),
                ]),
        ).await.expect("pipeline decision run");
        (serde_json::from_str(&output).unwrap(), host)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn shipped_pipelines_refuse_malformed_landing_decisions() {
        let invalid_dispositions = vec![
            json!([{"finding": 0, "disposition": "not-a-valid-disposition"}]),
            json!([{"finding": 0, "disposition": "accept-with-note"}]),
            json!([{"finding": 0, "disposition": "accept-with-note", "note": "  "}]),
            json!([{"finding": 0, "disposition": "accept-with-note", "note": 42}]),
            json!([{"finding": 0, "disposition": "contract-question", "note": "unclear"}]),
            json!([{"finding": 0, "disposition": "fix"}, {"finding": 0, "disposition": "fix"}]),
            json!([{"finding": 5, "disposition": "fix"}]),
            json!([null]),
            json!({"finding": 0}),
            json!("fix"),
            json!(null),
            json!([]),
        ];
        for source in DECISION_PIPELINES {
            for dispositions in &invalid_dispositions {
                let (output, host) = run_pipeline_decisions(source, vec![
                    json!({"nonce": "triage1-2", "verdict": "land", "dispositions": dispositions}),
                    json!({"nonce": "triage1-3", "verdict": "park"}),
                ], false).await;
                assert_eq!(output["outcome"], "parked", "accepted {dispositions}");
                assert!(
                    !host
                        .agent_requests
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|call| call.label.as_deref() == Some("land"))
                );
            }
        }
    }

    /// An optional field written as null says nothing, as leaving it out does.
    #[tokio::test(flavor = "current_thread")]
    async fn shipped_pipelines_take_an_answer_whose_optional_fields_are_null() {
        for source in DECISION_PIPELINES {
            let (output, _) = run_pipeline_decisions(
                source,
                vec![
                    json!({"nonce": "triage1-2", "verdict": "land", "note": null, "dispositions": [{"finding": 0, "disposition": "fix", "note": null}]}),
                    json!({"nonce": "triage2-3", "verdict": "park", "note": null, "dispositions": null}),
                ],
                true,
            )
            .await;
            assert_eq!(output["outcome"], "parked", "{output}");
            assert!(output["fixReport"].is_string(), "the repair ran: {output}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn shipped_pipelines_repair_and_reverify_before_reconsidering_land() {
        for source in DECISION_PIPELINES {
            let (output, host) = run_pipeline_decisions(source, vec![
                json!({"nonce": "triage1-2", "verdict": "land", "dispositions": [{"finding": 0, "disposition": "fix"}]}),
                json!({"nonce": "triage2-3", "verdict": "land", "dispositions": [{"finding": 0, "disposition": "accept-with-note", "note": "Explicitly accept the measured residue"}]}),
            ], true).await;
            assert_eq!(output["outcome"], "landed");
            let requests = host.agent_requests.lock().unwrap();
            let labels: Vec<_> = requests
                .iter()
                .filter_map(|call| call.label.as_deref())
                .collect();
            assert_eq!(
                &labels[labels.len() - 3..],
                &["fix:1", "verify:refix:1", "land"]
            );
            assert_eq!(
                host.event_posts.lock().unwrap().len(),
                3,
                "repair requires a new decision"
            );
            assert_eq!(
                *host.event_deliveries.lock().unwrap(),
                vec![
                    EventDelivery::One { event_seq: 1 },
                    EventDelivery::One { event_seq: 2 },
                    EventDelivery::One { event_seq: 3 },
                ]
            );
        }
    }

    /// A unit's staffing is read from the turns that built and verified it.
    /// A verifier set up on another family whose turn a model of the
    /// builder's family answered leaves a check no second family made.
    #[tokio::test(flavor = "current_thread")]
    async fn shipped_pipelines_report_the_models_that_built_and_verified() {
        let builder = ("opus", Some("claude"));
        let verifier = ("sol", Some("gpt"));
        let decisions = || {
            vec![
                json!({"nonce": "triage1-2", "verdict": "land", "dispositions": [{"finding": 0, "disposition": "fix"}]}),
                json!({"nonce": "triage2-3", "verdict": "land", "dispositions": [{"finding": 0, "disposition": "accept-with-note", "note": "Explicitly accept the measured residue"}]}),
            ]
        };
        for source in DECISION_PIPELINES {
            // The turns, in order: restate, build, verify, fix, verify, fix,
            // verify, land.
            let (output, _) = run_pipeline_decisions_answered(
                source,
                decisions(),
                true,
                &[
                    builder, builder, verifier, builder, verifier, builder, verifier, builder,
                ],
            )
            .await;
            let staffing = &output["staffing"];
            assert_eq!(staffing["cross_family"], true, "{staffing}");
            assert_eq!(
                staffing["verifier"],
                json!({
                    "calls": 3, "answered": 3, "models": ["sol"], "families": ["gpt"],
                    "model": "sol", "family": "gpt",
                })
            );
            let made_by = staffing
                .get("builder")
                .or_else(|| staffing.get("writer"))
                .expect("the role that made the unit");
            assert_eq!(made_by["model"], "opus", "{staffing}");
            assert_eq!(made_by["family"], "claude", "{staffing}");

            let (output, _) = run_pipeline_decisions_answered(
                source,
                decisions(),
                true,
                &[
                    builder, builder, verifier, builder, builder, builder, verifier, builder,
                ],
            )
            .await;
            let staffing = &output["staffing"];
            assert_eq!(staffing["cross_family"], false, "{staffing}");
            assert_eq!(staffing["verifier"]["model"], Value::Null);
            assert_eq!(staffing["verifier"]["families"], json!(["gpt", "claude"]));
        }
    }

    #[test]
    fn parse_workflow_rejects_a_syntax_error_in_the_defaults_literal() {
        let source = "export const defaults = { model: }; return true;";
        assert!(parse_workflow(source).unwrap_err().contains("SyntaxError"));
    }

    #[test]
    fn parse_workflow_checks_defaults_without_evaluating_them() {
        let source = "export const defaults = { model: unavailableAtParseTime() }; return true;";
        parse_workflow(source).expect("a valid defaults expression must only be compiled");
    }

    #[test]
    fn shipped_build_verify_parses() {
        parse_workflow(include_str!(
            "../../../shipped/skills/assembly/workflows/build-verify.js"
        ))
        .expect("shipped build-verify workflow parses");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn portable_meta_header_is_ignored_when_the_script_runs() {
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"export const meta = {"name":"portable","description":"runs unchanged"}; return {ok: true};"#,
                "null", CancellationToken::new(), None, ScriptCapabilities::default(),
            )
            .await
            .expect("portable script runs");
        assert_eq!(
            serde_json::from_str::<Value>(&output).unwrap(),
            json!({"ok": true})
        );
        assert_eq!(
            script_meta(
                r#"export const meta = {"name":"portable","description":"runs unchanged"};"#
            )
            .unwrap(),
            ScriptMeta {
                name: Some("portable".into()),
                description: Some("runs unchanged".into()),
                task: None,
                argument_schema: None,
                model_roles: Default::default(),
            }
        );
    }

    #[test]
    fn portable_meta_header_reads_java_script_and_json_object_forms() {
        let json_form =
            script_meta(r#"export const meta = {"name":"json","description":"quoted keys"};"#)
                .expect("JSON-form metadata");
        let java_script_form = script_meta(
            r#"export const meta = { task: { mode: "nested" }, name: "javascript", description: "bare keys" };"#,
        )
        .expect("JavaScript-form metadata");

        assert_eq!(
            json_form,
            ScriptMeta {
                name: Some("json".into()),
                description: Some("quoted keys".into()),
                task: None,
                argument_schema: None,
                model_roles: Default::default(),
            }
        );
        assert_eq!(
            java_script_form,
            ScriptMeta {
                name: Some("javascript".into()),
                description: Some("bare keys".into()),
                task: None,
                argument_schema: None,
                model_roles: Default::default(),
            }
        );

        let dollar_key_form = script_meta(
            r#"export const meta = { $name: "dollar", description: "valid JavaScript key" };"#,
        )
        .expect("JavaScript metadata with a dollar key");
        assert_eq!(dollar_key_form.name.as_deref(), None);
        assert_eq!(
            dollar_key_form.description.as_deref(),
            Some("valid JavaScript key")
        );
    }

    #[test]
    fn portable_meta_distinguishes_an_unreadable_key_from_an_absent_declaration() {
        let source = r#"export const meta = {
            $extension_1: { hint: "comma, brace}" }, // unrelated to the argument contract
            "argument\u0053chema" /* schema */ : {"type":"object"},
        };"#;
        let meta = script_meta(source).expect("decoded JSON key");
        assert_eq!(meta.argument_schema, Some(json!({"type": "object"})));
        assert_eq!(meta.name, None);

        for member in ["'name': 1", "['name']: 1", "...other", "1st: 1", "name"] {
            let source = format!("export const meta = {{ argumentSchema: {{}}, {member} }};");
            assert!(script_meta(&source).is_err(), "accepted {member}");
        }
    }

    #[test]
    fn portable_meta_header_reads_an_argument_schema() {
        let meta = script_meta(
            r#"export const meta = { name: "constrained", argumentSchema: {"type":"object","required":["task"],"properties":{"task":{"type":"string"}}} };"#,
        )
        .expect("portable metadata");

        assert_eq!(
            meta.argument_schema,
            Some(json!({
                "type": "object",
                "required": ["task"],
                "properties": {"task": {"type": "string"}}
            }))
        );
    }

    #[test]
    fn portable_meta_header_reads_an_opaque_task_identity() {
        let meta =
            script_meta(r#"export const meta = { task: "run-task-identity", name: "identity" };"#)
                .expect("portable metadata");

        assert_eq!(meta.task.as_deref(), Some("run-task-identity"));
    }

    #[test]
    fn workflow_authoring_guide_teaches_a_parseable_argument_schema() {
        let guide = include_str!("../../../shipped/skills/workflow-authoring/SKILL.md");
        let script_surface = guide
            .split_once("## The script surface")
            .expect("script surface section")
            .1;
        let example = script_surface
            .split_once("```js\n")
            .expect("JavaScript example")
            .1
            .split_once("\n```")
            .expect("complete JavaScript example")
            .0;

        let meta = script_meta(example).expect("documented metadata must parse");
        assert_eq!(
            meta.argument_schema,
            Some(json!({
                "type": "object",
                "required": ["subject"],
                "properties": {"subject": {"type": "string"}}
            }))
        );
    }

    /// The guide presents its independent-check script as one that runs as
    /// written, with the checker's model optional. Both hold only while the
    /// script and the surface agree.
    #[tokio::test(flavor = "current_thread")]
    async fn workflow_authoring_guide_check_example_runs_with_and_without_a_checker_model() {
        let guide = include_str!("../../../shipped/skills/workflow-authoring/SKILL.md");
        let example = guide
            .split_once("## An independent check")
            .expect("independent check section")
            .1
            .split_once("```js\n")
            .expect("JavaScript example")
            .1
            .split_once("\n```")
            .expect("complete JavaScript example")
            .0;

        let meta = script_meta(example).expect("example role declarations");
        assert!(
            meta.model_roles
                .values()
                .all(|role| role.default_model.is_none()),
            "the guide's example starts on any installation"
        );
        // The checker's model where the check runs: `None` inside for a check
        // that names none.
        for (args, checker) in [
            (r#"{"cwd":"/work","area":"request validation"}"#, None),
            (
                r#"{"cwd":"/work","area":"request validation","check":{}}"#,
                Some(None),
            ),
            (
                r#"{"cwd":"/work","area":"request validation","check":{"model":"second"}}"#,
                Some(Some("second")),
            ),
        ] {
            let host = Arc::new(SurfaceHost::new());
            let finding = json!({"file": "src/lib.rs", "line": 7, "claim": "length unchecked"});
            let verdict = json!({"holds": true, "evidence": "read line 7", "otherConcerns": ""});
            host.agent_outputs
                .lock()
                .unwrap()
                .extend([Ok(finding.clone()), Ok(verdict.clone())]);
            let mut roles = vec![("finder", None)];
            roles.extend(checker.map(|model| ("checker", model)));
            let bindings = role_models(&roles);
            let output = WorkflowEngine::new(EngineLimits::default())
                .execute_with_models(
                    example,
                    args,
                    CancellationToken::new(),
                    Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                    ScriptCapabilities::default(),
                    &bindings,
                )
                .await
                .expect("the documented script runs as written");

            let requests = host.agent_requests.lock().unwrap();
            assert_eq!(requests[0].model, None);
            let expected = if let Some(model) = checker {
                assert_eq!(requests.len(), 2);
                assert_eq!(requests[1].model.as_deref(), model);
                assert_eq!(requests[1].cwd.as_deref(), Some("/work"));
                assert!(requests[1].prompt.contains("length unchecked"));
                json!({"finding": finding, "verdict": verdict, "confirmed": true})
            } else {
                assert_eq!(requests.len(), 1);
                json!({"finding": finding, "verdict": null})
            };
            assert_eq!(serde_json::from_str::<Value>(&output).unwrap(), expected);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn agent_call_without_a_definition_omits_agent_from_the_host_request() {
        let host = Arc::new(SurfaceHost::new());
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"return await agent("inspect the unit", { model: "cheap" });"#,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("bare agent call");
        assert_eq!(serde_json::from_str::<Value>(&output).unwrap(), json!("ok"));

        let requests = host.agent_requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].agent, None);
        assert_eq!(requests[0].model.as_deref(), Some("cheap"));
        let serialised = serde_json::to_value(&requests[0]).expect("serialise request");
        assert!(
            serialised.get("agent").is_none(),
            "an unset agent must not perturb journal argument hashes: {serialised}"
        );
        assert!(
            serialised.get("task").is_none()
                && serialised.get("effort").is_none()
                && serialised.get("timeout_ms").is_none()
                && serialised.get("cwd").is_none()
                && serialised.get("isolation").is_none(),
            "unset call options must not perturb journal argument hashes: {serialised}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn agent_call_rejects_an_explicitly_empty_agent() {
        let host = Arc::new(SurfaceHost::new());
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"try {
                    await agent("inspect the unit", { agent: "" });
                } catch (error) {
                    return { name: error.name, message: error.message };
                }"#,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("empty agent validation is catchable");

        assert_eq!(
            serde_json::from_str::<Value>(&output).unwrap(),
            json!({"name": "AgentRequiredError", "message": "opts.agent is required"})
        );
        assert!(host.agent_requests.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn agent_call_rejects_unknown_options_before_dispatch() {
        let host = Arc::new(SurfaceHost::new());
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"try {
                    await agent("inspect the unit", { maxAttemps: 2 });
                } catch (error) {
                    return { name: error.name, message: error.message };
                }"#,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("unknown option rejection is catchable");

        assert_eq!(
            serde_json::from_str::<Value>(&output).unwrap(),
            json!({
                "name": "UnknownAgentOptionError",
                "message": "unknown agent() option 'maxAttemps'",
            })
        );
        assert!(host.agent_requests.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn uncaught_author_error_keeps_its_name_before_dispatch() {
        for (source, expected) in [
            (
                r#"await agent("inspect the unit", { bogusOption: true });"#,
                "UnknownAgentOptionError: unknown agent() option 'bogusOption'",
            ),
            (
                r#"await parallel([() => agent("inspect the unit", { bogusOption: true })]);"#,
                "UnknownAgentOptionError: unknown agent() option 'bogusOption'",
            ),
            (
                r#"await pipeline(["unit"], () => agent("inspect the unit", { bogusOption: true }));"#,
                "UnknownAgentOptionError: unknown agent() option 'bogusOption'",
            ),
            (
                r#"await agent("inspect the unit", { agent: "" });"#,
                "AgentRequiredError: opts.agent is required",
            ),
            (
                r#"await agent("inspect the unit", { tools: "file_read" });"#,
                "InvalidAgentOptionError: opts.tools must be an array of names",
            ),
            (
                r#"await agent(42);"#,
                "InvalidAgentPromptError: agent prompt must be a string",
            ),
            (
                r#"Math.random();"#,
                "NondeterministicCallError: Math.random is not available: a Swage script must be deterministic",
            ),
            (
                r#"const error = new Error("unnamed failure"); error.name = undefined; throw error;"#,
                "Error: unnamed failure",
            ),
        ] {
            let host = Arc::new(SurfaceHost::new());
            let error = WorkflowEngine::new(EngineLimits::default())
                .execute_hosted(
                    source,
                    "null",
                    CancellationToken::new(),
                    Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                    ScriptCapabilities::default(),
                )
                .await
                .expect_err("author error must fail the run");

            let message = error.to_string();
            assert!(
                message.contains(expected),
                "the recorded failure must retain {expected}: {message}"
            );
            assert!(host.agent_requests.lock().unwrap().is_empty());
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn agent_call_rejects_invalid_option_values_before_dispatch() {
        let host = Arc::new(SurfaceHost::new());
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"try {
                    await agent("inspect the unit", { maxAttempts: "many" });
                } catch (error) {
                    return { name: error.name, message: error.message };
                }"#,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("invalid option rejection is catchable");

        let error = serde_json::from_str::<Value>(&output).expect("error output");
        assert_eq!(error["name"], "InvalidAgentOptionError");
        assert!(
            error["message"]
                .as_str()
                .is_some_and(|message| !message.is_empty()),
            "invalid option must name its decoding failure: {error}"
        );
        assert!(host.agent_requests.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn agent_call_rejects_non_json_options_before_dispatch() {
        let host = Arc::new(SurfaceHost::new());
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"try {
                    await agent("inspect the unit", { schema: () => "not JSON" });
                } catch (error) {
                    return { name: error.name, message: error.message };
                }"#,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("non-JSON agent option rejection is catchable");

        assert_eq!(
            serde_json::from_str::<Value>(&output).expect("error output"),
            json!({
                "name": "InvalidAgentOptionError",
                "message": "agent() options must be JSON values",
            })
        );
        assert!(host.agent_requests.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn agent_start_rejects_non_json_options_before_dispatch() {
        let host = Arc::new(SurfaceHost::new());
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"try {
                    const handle = agentStart("inspect the unit", { schema: () => "not JSON" });
                    await handle.result;
                    return null;
                } catch (error) {
                    return { name: error.name, message: error.message };
                }"#,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("non-JSON agentStart option rejection is catchable");

        assert_eq!(
            serde_json::from_str::<Value>(&output).expect("error output"),
            json!({
                "name": "InvalidAgentOptionError",
                "message": "agentStart() options must be JSON values",
            })
        );
        assert!(host.agent_requests.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn non_json_workflow_arguments_fail_before_the_host_call() {
        let host = Arc::new(SurfaceHost::new());
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"try {
                    await workflow("child", () => "not JSON");
                } catch (error) {
                    return { name: error.name, message: error.message };
                }"#,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities {
                    composition: true,
                    ..ScriptCapabilities::default()
                },
            )
            .await
            .expect("non-JSON rejection is catchable");

        assert_eq!(
            serde_json::from_str::<Value>(&output).expect("error output"),
            json!({
                "name": "WorkflowArgumentsError",
                "message": "workflow() arguments must be JSON values",
            })
        );
        assert!(host.workflow_calls.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn parallel_and_pipeline_propagate_pre_spawn_author_errors() {
        for source in [
            r#"await parallel([() => agent("bad", { maxAttemps: 1 })]);"#,
            r#"await pipeline(["one"], () => agent("bad", { maxAttemps: 1 }));"#,
        ] {
            let host = Arc::new(SurfaceHost::new());
            let error = WorkflowEngine::new(EngineLimits::default())
                .execute_hosted(
                    source,
                    "null",
                    CancellationToken::new(),
                    Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                    ScriptCapabilities::default(),
                )
                .await
                .expect_err("author error must fail the run");
            assert!(
                error
                    .to_string()
                    .contains("unknown agent() option 'maxAttemps'"),
                "unexpected propagated error: {error:?}"
            );
            assert!(host.agent_requests.lock().unwrap().is_empty());
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn malformed_name_list_options_propagate_through_fan_out() {
        for (source, option) in [
            (
                r#"await parallel([() => agent("bad", { tools: "web_search" })]);"#,
                "tools",
            ),
            (
                r#"await pipeline(["one"], () => agent("bad", { skills: "testing" }));"#,
                "skills",
            ),
        ] {
            let host = Arc::new(SurfaceHost::new());
            let error = WorkflowEngine::new(EngineLimits::default())
                .execute_hosted(
                    source,
                    "null",
                    CancellationToken::new(),
                    Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                    ScriptCapabilities::default(),
                )
                .await
                .expect_err("author error must fail the run");
            assert!(
                error
                    .to_string()
                    .contains(&format!("opts.{option} must be an array of names")),
                "unexpected propagated error: {error:?}"
            );
            assert!(host.agent_requests.lock().unwrap().is_empty());
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn non_object_agent_options_propagate_through_fan_out() {
        for source in [
            r#"await parallel([() => agent("bad", null)]);"#,
            r#"await pipeline(["one"], () => agent("bad", null));"#,
        ] {
            let host = Arc::new(SurfaceHost::new());
            let error = WorkflowEngine::new(EngineLimits::default())
                .execute_hosted(
                    source,
                    "null",
                    CancellationToken::new(),
                    Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                    ScriptCapabilities::default(),
                )
                .await
                .expect_err("non-object options must fail the run");
            assert!(
                error
                    .to_string()
                    .contains("agent() options must be an object"),
                "unexpected propagated error: {error:?}"
            );
            assert!(host.agent_requests.lock().unwrap().is_empty());
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn agent_call_dispatches_with_recognised_options() {
        let host = Arc::new(SurfaceHost::new());
        WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"await agent("inspect the unit", {
                    agent: "worker", task: "review", model: "cheap", fallbackModel: "sonnet", effort: "low",
                    timeoutMs: 75, cwd: "/repo", isolation: "worktree",
                    schema: { type: "object" }, maxAttempts: 2, label: "inspect", phase: "review", identity: true,
                    session: { session_id: "00000000-0000-0000-0000-00000000000a", thread_id: "00000000-0000-0000-0000-00000000000b" },
                    skills: ["code-review", "testing"],
                    elements: ["current-work"], variables: { owner: "operator" }, assembly: "focused",
                }); return null;"#,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("recognised options dispatch");

        let requests = host.agent_requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(request.agent.as_deref(), Some("worker"));
        assert_eq!(request.task.as_deref(), Some("review"));
        assert_eq!(request.model.as_deref(), Some("cheap"));
        assert_eq!(request.fallback_model.as_deref(), Some("sonnet"));
        assert_eq!(request.timeout_ms, Some(75));
        assert_eq!(request.max_attempts, 2);
        assert_eq!(request.label.as_deref(), Some("inspect"));
        assert_eq!(request.phase.as_deref(), Some("review"));
        assert_eq!(request.identity, Some(true));
        assert_eq!(
            request.elements.as_deref(),
            Some(["current-work".to_string()].as_slice())
        );
        assert_eq!(request.variables.as_ref().unwrap()["owner"], "operator");
        assert_eq!(request.assembly.as_deref(), Some("focused"));
        assert_eq!(
            request.skills.as_deref(),
            Some(["code-review".to_string(), "testing".to_string()].as_slice())
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn identified_agent_call_preserves_a_successful_worker_result() {
        let host = Arc::new(SurfaceHost::new());
        host.agent_outputs
            .lock()
            .unwrap()
            .push_back(Ok(json!({"answer": "ready"})));
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"return await agent("gather", { identity: true, label: "source", phase: "research" });"#,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("identified success");

        assert_eq!(
            serde_json::from_str::<Value>(&output).expect("output"),
            json!({
                "label": "source",
                "phase": "research",
                "output": {"answer": "ready"},
                "failure": null,
                "answeredBy": {"model": null, "family": null},
            })
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn identified_agent_call_preserves_a_genuine_null_worker_result() {
        let host = Arc::new(SurfaceHost::new());
        host.agent_outputs
            .lock()
            .unwrap()
            .push_back(Ok(Value::Null));
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"return await agent("gather", { identity: true, label: "empty source", phase: "research" });"#,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("identified null success");

        assert_eq!(
            serde_json::from_str::<Value>(&output).expect("output"),
            json!({
                "label": "empty source",
                "phase": "research",
                "output": null,
                "failure": null,
                "answeredBy": {"model": null, "family": null},
            })
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn identified_agent_call_reports_schema_exhaustion_without_losing_its_leg() {
        let host = Arc::new(SurfaceHost::new());
        host.agent_outputs
            .lock()
            .unwrap()
            .push_back(Err(WorkflowHostError::SchemaExhausted {
                host_reference: None,
                message: "SchemaExhaustedError: no valid object".into(),
            }));
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"return await agent("gather", { identity: true, label: "schema leg", phase: "research", schema: {type: "object"} });"#,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("identified schema collapse");

        assert_eq!(
            serde_json::from_str::<Value>(&output).expect("output"),
            json!({
                "label": "schema leg",
                "phase": "research",
                "output": null,
                "failure": {"message": "SchemaExhaustedError: no valid object"},
                "answeredBy": null,
            })
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn parallel_preserves_an_identified_operational_failure() {
        let host = Arc::new(SurfaceHost::new());
        host.agent_outputs
            .lock()
            .unwrap()
            .push_back(Err("provider unavailable".into()));
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"return await parallel([() => agent("gather", { identity: true, label: "network leg", phase: "research" })]);"#,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("parallel collapse");

        assert_eq!(
            serde_json::from_str::<Value>(&output).expect("output"),
            json!([{
                "label": "network leg",
                "phase": "research",
                "output": null,
                "failure": {"message": "provider unavailable"},
                "answeredBy": null,
            }])
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn parallel_preserves_an_identified_empty_output_failure() {
        let host = Arc::new(SurfaceHost::new());
        host.agent_outputs
            .lock()
            .unwrap()
            .push_back(Ok(json!("   ")));
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"return await parallel([() => agent("gather", { identity: true, label: "empty leg", phase: "research" })]);"#,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("parallel collapse");

        assert_eq!(
            serde_json::from_str::<Value>(&output).expect("output"),
            json!([{
                "label": "empty leg",
                "phase": "research",
                "output": null,
                "failure": {"message": "agent returned empty output"},
                "answeredBy": null,
            }])
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn invalid_identified_phase_propagates_through_parallel() {
        let host = Arc::new(SurfaceHost::new());
        let error = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"await parallel([() => agent("gather", { identity: true, phase: 1 })]);"#,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect_err("invalid identified phase must fail the run");

        assert!(
            error.to_string().contains("opts.phase must be a string"),
            "unexpected propagated error: {error:?}"
        );
        assert!(host.agent_requests.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn invalid_identity_option_propagates_through_pipeline() {
        let host = Arc::new(SurfaceHost::new());
        let error = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"await pipeline(["source"], () => agent("gather", { identity: "yes" }));"#,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect_err("invalid identity option must fail the run");

        assert!(
            error
                .to_string()
                .contains("opts.identity must be a boolean"),
            "unexpected propagated error: {error:?}"
        );
        assert!(host.agent_requests.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn agent_call_projects_named_task_to_the_host() {
        let host = Arc::new(SurfaceHost::new());
        WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"await agent("review", { task: "strict-review" }); return null;"#,
                "null",
                CancellationToken::new(),
                Some(host.clone()),
                ScriptCapabilities::default(),
            )
            .await
            .expect("task call");
        assert_eq!(
            host.agent_requests.lock().unwrap()[0].task.as_deref(),
            Some("strict-review")
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn concurrent_agent_calls_preserve_authored_string_prompts() {
        let host = Arc::new(SurfaceHost::new());
        WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"
                await Promise.all([
                    agent("First worker: preserve punctuation — and spacing.\nSecond line.", {
                        task: "strict-review"
                    }),
                    agent("  Second worker keeps surrounding topics & symbols: <>&  ", {
                        task: "strict-review"
                    }),
                ]);
                return null;
                "#,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("concurrent prompt dispatch");

        let mut prompts = host
            .agent_requests
            .lock()
            .unwrap()
            .iter()
            .map(|request| request.prompt.clone())
            .collect::<Vec<_>>();
        prompts.sort();
        assert_eq!(
            prompts,
            vec![
                "  Second worker keeps surrounding topics & symbols: <>&  ".to_string(),
                "First worker: preserve punctuation — and spacing.\nSecond line.".to_string(),
            ]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn object_prompts_are_catchably_rejected_before_concurrent_dispatch() {
        let host = Arc::new(SurfaceHost::new());
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"
                try {
                    await Promise.all([
                        agent({ task: "First authored task" }),
                        agent({ task: "Second authored task" }),
                    ]);
                } catch (error) {
                    return { name: error.name, message: error.message };
                }
                return "unexpected";
                "#,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("invalid prompt rejection is catchable");

        assert_eq!(
            serde_json::from_str::<Value>(&output).unwrap(),
            json!({
                "name": "InvalidAgentPromptError",
                "message": "agent prompt must be a string",
            }),
            "host received invalid prompts: {:?}",
            host.agent_requests.lock().unwrap()
        );
        assert!(host.agent_requests.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn agent_start_rejects_an_undefined_prompt_before_dispatch() {
        let host = Arc::new(SurfaceHost::new());
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"
                try {
                    agentStart(undefined, { task: "strict-review" });
                } catch (error) {
                    return { name: error.name, message: error.message };
                }
                return "unexpected";
                "#,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("invalid agentStart prompt rejection is catchable");

        assert_eq!(
            serde_json::from_str::<Value>(&output).unwrap(),
            json!({
                "name": "InvalidAgentPromptError",
                "message": "agentStart prompt must be a string",
            })
        );
        assert!(host.agent_requests.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn agent_call_keeps_requested_placement_and_passes_the_resolved_path_separately() {
        let host = Arc::new(SurfaceHost::new());
        WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"await agent("isolated", { cwd: "/repo", isolation: "worktree" }); return null;"#,
                "null",
                CancellationToken::new(),
                Some(host.clone()),
                ScriptCapabilities::default(),
            )
            .await
            .expect("placement call");
        let requests = host.agent_requests.lock().unwrap();
        assert_eq!(requests[0].cwd.as_deref(), Some("/repo"));
        assert_eq!(
            requests[0].isolation,
            Some(swage_protocol::client::workflow::WorkerIsolation::Worktree)
        );
        let serialised = serde_json::to_value(&requests[0]).unwrap();
        assert_eq!(serialised["cwd"], "/repo");
        assert_eq!(serialised["isolation"], "worktree");
        assert_eq!(
            host.resolved_working_directories.lock().unwrap()[0].as_deref(),
            Some("/runtime/worktrees/worker-0")
        );
    }

    #[tokio::test]
    async fn agent_start_handles_report_distinct_resolved_directories_for_isolated_siblings() {
        let host = Arc::new(SurfaceHost::new());
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"
                const left = agentStart("inspect left", { cwd: "/repo", isolation: "worktree" });
                const right = agentStart("inspect right", { cwd: "/repo", isolation: "worktree" });
                await Promise.all([left.result, right.result]);
                return { left: left.workingDirectory, right: right.workingDirectory };
                "#,
                "null",
                CancellationToken::new(),
                Some(host.clone()),
                ScriptCapabilities::default(),
            )
            .await
            .expect("isolated sibling calls");

        assert_eq!(
            serde_json::from_str::<Value>(&output).unwrap(),
            json!({
                "left": "/runtime/worktrees/worker-0",
                "right": "/runtime/worktrees/worker-1",
            })
        );
        let requests = host.agent_requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(
            requests
                .iter()
                .all(|request| request.cwd.as_deref() == Some("/repo"))
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn agent_call_projects_effort_timeout_and_tool_options_to_the_host() {
        let host = Arc::new(SurfaceHost::new());
        WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"await agent("bounded work", { effort: "high", minEffort: "medium", timeoutMs: 75, tools: ["web_search", "url_fetch"] }); return null;"#,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("agent call");
        let requests = host.agent_requests.lock().unwrap();
        let serialised = serde_json::to_value(&requests[0]).expect("serialise request");
        assert_eq!(serialised["effort"], "high");
        assert_eq!(serialised["min_effort"], "medium");
        assert_eq!(serialised["timeout_ms"], 75);
        assert_eq!(
            serialised["tools"],
            serde_json::json!(["web_search", "url_fetch"])
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn shipped_triage_workflow_dispatches_its_configured_workers() {
        let host = Arc::new(SurfaceHost::new());
        host.agent_outputs.lock().unwrap().extend([
            Ok(json!({
                "criteria": "surface",
                "criteria_why": "clear boundary",
                "obligations": [],
                "queue_strikes": [],
            })),
            Ok(json!("proposal written")),
        ]);
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_with_models(
                include_str!("../../../shipped/skills/assembly/workflows/triage-wave.js"),
                r#"{
                    "repo":".","commissionPath":"commission.md","spinePath":"spine.md",
                    "retiredPath":"retired.md","ledgerPath":"ledger.md",
                    "obligationsDir":"obligations","tasksPath":"TASKS.md",
                    "outPath":"proposal.md","waves":1
                }"#,
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
                &role_models(&[
                    ("proposer", Some("proposal-worker")),
                    ("reducer", Some("reducer-worker")),
                ]),
            )
            .await
            .expect("shipped workflow");
        assert_eq!(
            serde_json::from_str::<Value>(&output).expect("workflow output"),
            json!({"proposals": 1, "summary": "proposal written", "document": "proposal.md"})
        );
        let requests = host.agent_requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].agent, None);
        assert_eq!(requests[0].label.as_deref(), Some("propose:0"));
        assert_eq!(requests[0].model.as_deref(), Some("proposal-worker"));
        assert_eq!(
            requests[0].effort,
            Some(swage_protocol::client::settings::Effort::Low)
        );
        assert_eq!(requests[1].agent, None);
        assert_eq!(requests[1].label.as_deref(), Some("reduce"));
        assert_eq!(requests[1].model.as_deref(), Some("reducer-worker"));
        assert_eq!(
            requests[1].effort,
            Some(swage_protocol::client::settings::Effort::Medium)
        );
    }

    /// Runs the shipped judgement wave over one high-risk session, its sweep
    /// set up on no model of its own and its deep pass on `deep-key`, with
    /// the caller naming `driver_family` as the family that drove. The host
    /// answers a call by `stand_ins`.
    async fn judgement_wave_staffing(
        driver_family: &str,
        stand_ins: StandIns<'_>,
    ) -> (Value, Arc<SurfaceHost>) {
        let answered_by = stood_in_for(stand_ins);
        let mut host = SurfaceHost::new();
        host.script = Some(Box::new(move |request: &AgentCallRequest| Scripted {
            output: None,
            answered_by: answered_by(request),
        }));
        let host = Arc::new(host);
        let args = json!({
            "driverFamily": driver_family,
            "findingsRef": "severity vocabulary",
            "deep": {"model": "deep-alias", "effort": "high"},
            "sessions": [{
                "id": "session", "evidenceDir": "/evidence", "charter": "fixture",
                "riskTier": "high", "sampleSize": 1,
            }],
        });
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_with_models(
                include_str!("../../../shipped/skills/shakedown/workflows/judgement-wave.js"),
                &args.to_string(),
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
                &RoleModels {
                    families: BTreeMap::from([("deep".into(), "claude".into())]),
                    ..role_models(&[("sweep", None), ("deep", Some("deep-key"))])
                },
            )
            .await
            .expect("shipped judgement wave");
        let staffing = serde_json::from_str::<Value>(&output).unwrap()["staffing"].clone();
        (staffing, host)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn shipped_judgement_wave_runs_each_pass_on_its_role_and_says_what_judged() {
        let (staffing, host) = judgement_wave_staffing(
            "gpt",
            &[
                (None, "sol", Some("gpt")),
                (Some("deep-key"), "deep-key", Some("claude")),
            ],
        )
        .await;
        let requests = host.agent_requests.lock().unwrap();
        let model_for = |label| {
            requests
                .iter()
                .find(|request| request.label.as_deref() == Some(label))
                .and_then(|request| request.model.as_deref())
        };
        assert_eq!(model_for("sweep:session"), None);
        assert_eq!(model_for("deep:session"), Some("deep-key"));
        // The sweep named no model and ran on the conversation's own, which
        // the result names. It was of the driver's family; the deep pass was
        // not.
        assert_eq!(
            staffing,
            json!({
                "sweep": {
                    "calls": 1, "answered": 1, "models": ["sol"], "families": ["gpt"],
                    "model": "sol", "family": "gpt", "cross_family": false,
                },
                "deep": {
                    "calls": 1, "answered": 1, "models": ["deep-key"], "families": ["claude"],
                    "model": "deep-key", "family": "claude", "cross_family": true,
                },
            })
        );
    }

    /// The deep pass is set up on a Claude model, and a model of the
    /// driver's family answers in its place: the claim follows the answer.
    #[tokio::test(flavor = "current_thread")]
    async fn shipped_judgement_wave_judges_by_the_model_that_answered_a_pass() {
        let (staffing, _) = judgement_wave_staffing(
            "gpt",
            &[
                (None, "sol", Some("gpt")),
                (Some("deep-key"), "sol", Some("gpt")),
            ],
        )
        .await;
        assert_eq!(staffing["deep"]["model"], "sol");
        assert_eq!(staffing["deep"]["cross_family"], false);
    }

    /// A word that names no family is no family to differ from, and a judge
    /// whose family is not known differs from none.
    #[tokio::test(flavor = "current_thread")]
    async fn shipped_judgement_wave_calls_no_judge_cross_family_on_an_unknown_family() {
        let (staffing, _) = judgement_wave_staffing(
            "unknown",
            &[
                (None, "sol", Some("gpt")),
                (Some("deep-key"), "deep-key", Some("claude")),
            ],
        )
        .await;
        assert_eq!(staffing["sweep"]["cross_family"], Value::Null);
        assert_eq!(staffing["deep"]["cross_family"], Value::Null);
        assert_eq!(staffing["deep"]["family"], "claude");

        let (staffing, _) = judgement_wave_staffing(
            "gpt",
            &[
                (None, "sol", Some("gpt")),
                (Some("deep-key"), "house-model", None),
            ],
        )
        .await;
        assert_eq!(staffing["deep"]["model"], "house-model");
        assert_eq!(staffing["deep"]["family"], Value::Null);
        assert_eq!(staffing["deep"]["cross_family"], Value::Null);
    }

    /// A GPT model answers what is asked of `sol-key` and a Claude model what
    /// is asked of `opus-key`: two readers of two families, each answered by
    /// the model it was set up on.
    const TWO_FAMILIES: StandIns<'static> = &[
        (Some("sol-key"), "sol", Some("gpt")),
        (Some("opus-key"), "opus", Some("claude")),
    ];

    /// Readers `first` and `second` set up on `sol-key` and `opus-key`, of
    /// the GPT and Claude families.
    fn two_readers() -> RoleModels {
        RoleModels {
            families: BTreeMap::from([
                ("first".into(), "gpt".into()),
                ("second".into(), "claude".into()),
            ]),
            ..role_models(&[("first", Some("sol-key")), ("second", Some("opus-key"))])
        }
    }

    /// Runs a shipped script on a host that answers each call as `script`
    /// says, and returns the script's result.
    async fn run_shipped(
        source: &str,
        args: Value,
        models: &RoleModels,
        script: impl Fn(&AgentCallRequest) -> Scripted + Send + Sync + 'static,
    ) -> Value {
        let mut host = SurfaceHost::new();
        host.script = Some(Box::new(script));
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_with_models(
                source,
                &args.to_string(),
                CancellationToken::new(),
                Some(Arc::new(host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
                models,
            )
            .await
            .expect("shipped workflow");
        serde_json::from_str(&output).expect("JSON result")
    }

    fn no_valid_reply() -> Result<Value, WorkflowHostError> {
        Err(WorkflowHostError::SchemaExhausted {
            host_reference: None,
            message: "SchemaExhaustedError: no valid object".into(),
        })
    }

    /// Runs the shipped draft review over one lens with the two readers set
    /// up on two families. A call is answered by `stand_ins`, and an attack
    /// whose label starts with one of `lost` gets no reply that validates.
    async fn draft_review(stand_ins: StandIns<'_>, lost: &'static [&'static str]) -> Value {
        draft_review_through(&["consistency"], stand_ins, lost).await
    }

    async fn draft_review_through(
        lenses: &[&str],
        stand_ins: StandIns<'_>,
        lost: &'static [&'static str],
    ) -> Value {
        let answered_by = stood_in_for(stand_ins);
        run_shipped(
            include_str!("../../../shipped/skills/commission/workflows/draft-review.js"),
            json!({"draft": "Notes are kept.", "lenses": lenses}),
            &two_readers(),
            move |request: &AgentCallRequest| {
                let label = request.label.as_deref().unwrap_or_default();
                let output = if lost.iter().any(|prefix| label.starts_with(prefix)) {
                    no_valid_reply()
                } else if label.starts_with("attack:") {
                    Ok(json!({"findings": [{"severity": "material", "claim": "two clauses disagree"}]}))
                } else {
                    Ok(json!({
                        "material_findings": [], "reopen_prompts": [],
                        "traceability_gaps": [], "held_findings_count": 0,
                    }))
                };
                Scripted {
                    output: Some(output),
                    answered_by: answered_by(request),
                }
            },
        )
        .await
    }

    #[tokio::test(flavor = "current_thread")]
    async fn shipped_draft_review_names_the_models_that_read_the_draft() {
        let output = draft_review(TWO_FAMILIES, &[]).await;
        assert_eq!(output["cross_family"], true, "{output}");
        assert_eq!(
            output["readers"],
            json!({
                "first": {
                    "calls": 2, "answered": 2, "models": ["sol"], "families": ["gpt"],
                    "model": "sol", "family": "gpt", "attacks": 1, "attacks_answered": 1,
                },
                "second": {
                    "calls": 2, "answered": 2, "models": ["opus"], "families": ["claude"],
                    "model": "opus", "family": "claude", "attacks": 1, "attacks_answered": 1,
                },
            })
        );
        assert_eq!(output["findings"][0]["by"], "first");
        assert_eq!(output["findings"][0]["family"], "gpt");
        assert_eq!(output["findings"][1]["family"], "claude");
        assert_eq!(output["reviews"][0]["family"], "gpt");
    }

    /// One reader's attacks all fail and its merge still answers: both
    /// readers worked, on two families, and only one of them read the draft.
    #[tokio::test(flavor = "current_thread")]
    async fn shipped_draft_review_claims_no_second_family_where_one_readers_attacks_all_failed() {
        let output = draft_review(TWO_FAMILIES, &["attack:first"]).await;
        assert_eq!(output["cross_family"], false, "{output}");
        let first = &output["readers"]["first"];
        assert_eq!(first["attacks"], 1);
        assert_eq!(first["attacks_answered"], 0);
        assert_eq!(first["answered"], 1, "its merge answered: {first}");
        assert_eq!(first["family"], "gpt");
        assert_eq!(output["readers"]["second"]["attacks_answered"], 1);
    }

    /// The second reader is set up on a Claude model and a GPT model answers
    /// in its place.
    #[tokio::test(flavor = "current_thread")]
    async fn shipped_draft_review_claims_no_second_family_where_one_family_answered_for_both() {
        let output = draft_review(
            &[
                (Some("sol-key"), "sol", Some("gpt")),
                (Some("opus-key"), "sol", Some("gpt")),
            ],
            &[],
        )
        .await;
        assert_eq!(output["cross_family"], false, "{output}");
        assert_eq!(output["readers"]["second"]["model"], "sol");
        assert_eq!(output["readers"]["second"]["family"], "gpt");
    }

    /// Each reader's attack through one of the two lenses fails: the draft was
    /// read twice, by two families, and through neither lens by both.
    #[tokio::test(flavor = "current_thread")]
    async fn shipped_draft_review_claims_no_second_family_where_no_lens_was_read_twice() {
        let lenses = ["consistency", "agent-reader"];
        let output = draft_review_through(
            &lenses,
            TWO_FAMILIES,
            &["attack:first:0", "attack:second:1"],
        )
        .await;
        for reader in ["first", "second"] {
            assert_eq!(output["readers"][reader]["attacks"], 2, "{output}");
            assert_eq!(output["readers"][reader]["attacks_answered"], 1);
        }
        assert_eq!(output["cross_family"], false, "{output}");
        let output = draft_review_through(&lenses, TWO_FAMILIES, &[]).await;
        assert_eq!(output["cross_family"], true, "{output}");
    }

    /// Runs the shipped grounding over two candidates, each judged built by
    /// its finder and confirmed by its verifier. The first reader finds the
    /// first candidate and verifies the second. A call is answered by the
    /// model it asked for, except that `strays` names who answers a call
    /// whose label starts with its first part.
    async fn grounding(strays: &'static [(&'static str, &'static str, &'static str)]) -> Value {
        grounding_where(strays, |label| {
            Ok(if label.starts_with("verify:") {
                json!({
                    "confirmed_built": true, "reason": "it is there",
                    "evidence": "src/notes.rs", "out_of_scope_concerns": "",
                })
            } else {
                found("built")
            })
        })
        .await
    }

    fn found(built: &str) -> Value {
        json!({
            "built": built, "evidence": "src/notes.rs",
            "files": ["src/notes.rs"], "observed_vs_inferred": "observed",
        })
    }

    async fn grounding_where(
        strays: &'static [(&'static str, &'static str, &'static str)],
        reply: impl Fn(&str) -> Result<Value, WorkflowHostError> + Send + Sync + 'static,
    ) -> Value {
        let answered_by = stood_in_for(TWO_FAMILIES);
        run_shipped(
            include_str!("../../../shipped/skills/commission/workflows/grounding.js"),
            json!({
                "repo": "/repo",
                "candidates": [
                    {"id": "c1", "feature": "Notes are kept."},
                    {"id": "c2", "feature": "Notes are found again."},
                ],
            }),
            &two_readers(),
            move |request: &AgentCallRequest| {
                let label = request.label.as_deref().unwrap_or_default();
                let stray = strays
                    .iter()
                    .find(|(prefix, _, _)| label.starts_with(prefix))
                    .map(|(_, model, family)| {
                        (Some((*model).to_owned()), Some((*family).to_owned()))
                    });
                Scripted {
                    output: Some(reply(label)),
                    answered_by: stray.or_else(|| answered_by(request)),
                }
            },
        )
        .await
    }

    #[tokio::test(flavor = "current_thread")]
    async fn shipped_grounding_sheds_what_two_families_found_and_confirmed() {
        let output = grounding(&[]).await;
        assert_eq!(output["cross_family"], true, "{output}");
        let list = output["cut_keep_list"].as_array().expect("cut/keep list");
        assert_eq!(list.len(), 2);
        assert_eq!(list[0]["verdict"], "shed", "{output}");
        assert_eq!(list[0]["finder"], "first");
        assert_eq!(list[0]["finder_family"], "gpt");
        assert_eq!(list[0]["verifier_family"], "claude");
        assert_eq!(list[0]["cross_family"], true);
        assert_eq!(list[1]["verdict"], "shed", "{output}");
        assert_eq!(list[1]["finder_family"], "claude");
        assert_eq!(list[1]["verifier_family"], "gpt");
    }

    /// The first reader's confirm of the second candidate is answered by a
    /// model of the family that found it. That candidate is kept; the other,
    /// found and confirmed by two families, still sheds.
    #[tokio::test(flavor = "current_thread")]
    async fn shipped_grounding_keeps_a_candidate_one_family_found_and_confirmed() {
        let output = grounding(&[("verify:first", "opus", "claude")]).await;
        let list = output["cut_keep_list"].as_array().expect("cut/keep list");
        assert_eq!(list[0]["verdict"], "shed", "{output}");
        assert_eq!(list[0]["cross_family"], true);
        assert_eq!(list[1]["verdict"], "keep", "{output}");
        assert_eq!(list[1]["confirmed_built"], true);
        assert_eq!(list[1]["finder_family"], "claude");
        assert_eq!(list[1]["verifier_family"], "claude");
        assert_eq!(list[1]["cross_family"], false);
        // Over the whole run the first reader answered from both families.
        assert_eq!(output["cross_family"], false);
        assert_eq!(output["readers"]["first"]["family"], Value::Null);
    }

    /// The first candidate's verifier fails outright. What its finder found
    /// is kept beside it, and one confirmed candidate does not speak for both.
    #[tokio::test(flavor = "current_thread")]
    async fn shipped_grounding_keeps_the_find_beside_a_verifier_that_failed() {
        let output = grounding_where(&[], |label| {
            if label.starts_with("verify:second") {
                Err(WorkflowHostError::Message("connection lost".into()))
            } else if label.starts_with("verify:") {
                Ok(json!({
                    "confirmed_built": true, "reason": "it is there",
                    "evidence": "src/notes.rs", "out_of_scope_concerns": "",
                }))
            } else {
                Ok(found("built"))
            }
        })
        .await;
        let lost = &output["cut_keep_list"][0];
        assert_eq!(lost["verdict"], "keep", "{output}");
        assert_eq!(lost["finder_family"], "gpt", "{output}");
        assert_eq!(lost["built"], "built");
        assert_eq!(lost["verifier_family"], Value::Null);
        assert_eq!(lost["cross_family"], false);
        assert_eq!(output["cut_keep_list"][1]["cross_family"], true);
        assert_eq!(output["cross_family"], false, "{output}");
    }

    /// Two finders of two families each read a candidate of their own and
    /// found it unbuilt, so nothing was read by both.
    #[tokio::test(flavor = "current_thread")]
    async fn shipped_grounding_claims_nothing_about_families_where_nothing_was_verified() {
        let output = grounding_where(&[], |_| Ok(found("not_built"))).await;
        assert_eq!(output["readers"]["first"]["answered"], 1, "{output}");
        assert_eq!(output["readers"]["second"]["answered"], 1);
        assert_eq!(output["cross_family"], Value::Null, "{output}");
    }

    /// Runs the shipped commitment audit over one transcript and one
    /// commitment, its readers set up on two families and its miners on the
    /// models given.
    async fn commitment_audit(miners: [&str; 2]) -> Value {
        commitment_audit_losing(miners, &[]).await
    }

    /// The same audit over two transcripts and two commitments where `lost`
    /// names any calls that never answer.
    async fn commitment_audit_losing(
        miners: [&str; 2],
        lost: &'static [(&'static str, &'static str)],
    ) -> Value {
        commitment_audit_where(miners, lost, |_, _| mined("", true)).await
    }

    /// What a miner answers with: whole or not, with a want or, where `note`
    /// says it found nothing, without.
    fn mined(note: &str, whole: bool) -> Value {
        let wants = if note == "nothing found" {
            json!([])
        } else {
            json!([{"want": "notes are kept", "quote": "keep my notes"}])
        };
        json!({"read_complete": whole, "read_note": note, "wants": wants})
    }

    /// The same audit where `reading` answers for each miner's call, told
    /// the call's label and how many that miner has made, this one included.
    async fn commitment_audit_where(
        miners: [&str; 2],
        lost: &'static [(&'static str, &'static str)],
        reading: impl Fn(&str, usize) -> Value + Send + Sync + 'static,
    ) -> Value {
        let calls = std::sync::Mutex::new(BTreeMap::<String, usize>::new());
        let (transcripts, commitments) = if lost.is_empty() {
            (
                json!(["transcript.jsonl"]),
                json!([{"id": "C1", "text": "Notes are kept."}]),
            )
        } else {
            (
                json!(["monday.jsonl", "tuesday.jsonl"]),
                json!([
                    {"id": "C1", "text": "Notes are kept."},
                    {"id": "C2", "text": "Notes are found again."},
                ]),
            )
        };
        let answered_by = stood_in_for(&[
            (Some("sol-key"), "sol", Some("gpt")),
            (Some("opus-key"), "opus", Some("claude")),
            (Some("light-key"), "haiku", Some("claude")),
        ]);
        run_shipped(
            include_str!("../../../shipped/skills/commission/workflows/commitment-audit.js"),
            json!({
                "transcripts": transcripts,
                "commitments": commitments,
            }),
            &role_models(&[
                ("miner.first", Some(miners[0])),
                ("miner.second", Some(miners[1])),
                ("reader.first", Some("sol-key")),
                ("reader.second", Some("opus-key")),
            ]),
            move |request: &AgentCallRequest| {
                let label = request.label.as_deref().unwrap_or_default();
                let output = if label.starts_with("mine:") {
                    let mut calls = calls.lock().expect("calls");
                    let made = calls.entry(label.to_owned()).or_default();
                    *made += 1;
                    reading(label, *made)
                } else if label.starts_with("diff:") {
                    json!({"unmatched": [], "out_of_scope_concerns": ""})
                } else {
                    json!({
                        "cheapest_implementation": "a file", "hollow": false,
                        "covered_by_siblings": "", "reason": "the words force it",
                        "out_of_scope_concerns": "",
                    })
                };
                let unanswered = lost
                    .iter()
                    .any(|(call, about)| label.starts_with(call) && request.prompt.contains(about));
                Scripted {
                    output: Some(if unanswered {
                        no_valid_reply()
                    } else {
                        Ok(output)
                    }),
                    answered_by: answered_by(request),
                }
            },
        )
        .await
    }

    /// Two readers of two families stand over two miners of one: the audit
    /// was read by a second family and mined by only one.
    #[tokio::test(flavor = "current_thread")]
    async fn shipped_commitment_audit_claims_a_second_family_only_where_it_mined_and_read() {
        let output = commitment_audit(["light-key", "light-key"]).await;
        assert_eq!(output["reading_cross_family"], true, "{output}");
        assert_eq!(output["mining_cross_family"], false, "{output}");
        assert_eq!(output["cross_family"], false);
        assert_eq!(
            output["miners"]["first"],
            json!({
                "calls": 1, "answered": 1, "models": ["haiku"], "families": ["claude"],
                "model": "haiku", "family": "claude",
            })
        );
        assert_eq!(output["readers"]["first"]["model"], "sol");
        assert_eq!(output["hollow_verdicts"][0]["family"], "gpt");

        let output = commitment_audit(["sol-key", "opus-key"]).await;
        assert_eq!(output["mining_cross_family"], true, "{output}");
        assert_eq!(output["cross_family"], true);
    }

    /// A miner that found nothing reads again. Whether its transcript is
    /// covered and whether a gap is reported are settled together, by the
    /// last reading.
    #[tokio::test(flavor = "current_thread")]
    async fn shipped_commitment_audit_reports_a_gap_only_where_no_reading_covered_the_transcript() {
        let nothing = "nothing found";
        for (first, second, covered) in [
            (mined(nothing, false), mined("", true), true),
            (mined(nothing, true), mined("", true), true),
            (mined(nothing, false), mined("the last page", false), false),
            (mined(nothing, true), mined("the last page", false), false),
            (mined(nothing, false), mined(nothing, true), false),
        ] {
            let case = format!("{first} then {second}");
            let output =
                commitment_audit_where(["sol-key", "opus-key"], &[], move |label, made| {
                    match (label, made) {
                        ("mine:first", 1) => first.clone(),
                        ("mine:first", _) => second.clone(),
                        _ => mined("", true),
                    }
                })
                .await;
            assert_eq!(output["mining_cross_family"], covered, "{case}: {output}");
            let gaps = output["mining_gaps"].as_array().expect("gaps");
            assert_eq!(gaps.len(), usize::from(!covered), "{case}: {output}");
            for gap in gaps {
                assert_eq!(gap["reader"], "first", "{case}");
                assert_eq!(gap["path"], "transcript.jsonl", "{case}");
            }
            assert_eq!(output["miners"]["first"]["families"], json!(["gpt"]));
            assert_eq!(output["miners"]["second"]["families"], json!(["claude"]));
        }
    }

    /// Each miner reads a transcript the other lost, and each reader judges a
    /// line the other lost. Two families worked throughout and nothing they
    /// did was done twice.
    #[tokio::test(flavor = "current_thread")]
    async fn shipped_commitment_audit_claims_no_second_family_for_work_done_once() {
        let output = commitment_audit_losing(
            ["sol-key", "opus-key"],
            &[
                ("mine:first", "monday.jsonl"),
                ("mine:second", "tuesday.jsonl"),
                ("hollow:first:C1", ""),
                ("hollow:second:C2", ""),
            ],
        )
        .await;
        for side in ["miners", "readers"] {
            assert_eq!(output[side]["first"]["family"], "gpt", "{output}");
            assert_eq!(output[side]["second"]["family"], "claude", "{output}");
        }
        assert_eq!(output["mining_cross_family"], false, "{output}");
        assert_eq!(output["reading_cross_family"], false, "{output}");
        assert_eq!(output["cross_family"], false);
        let families = output["hollow_verdicts"]
            .as_array()
            .expect("hollow verdicts")
            .iter()
            .map(|verdict| {
                (
                    format!("{}:{}", verdict["reader"], verdict["id"]).replace('"', ""),
                    verdict["family"].clone(),
                )
            })
            .collect::<BTreeMap<_, _>>();
        assert_eq!(
            families,
            BTreeMap::from([
                ("first:C1".into(), Value::Null),
                ("first:C2".into(), json!("gpt")),
                ("second:C1".into(), json!("claude")),
                ("second:C2".into(), Value::Null),
            ])
        );
    }

    /// Runs the shipped preservation review over a candidate that adds a
    /// claim, its two readers set up on two families. A call whose label
    /// starts with one of `lost` gets no reply that validates.
    async fn preservation(lost: &'static [&'static str]) -> Value {
        let answered_by = stood_in_for(TWO_FAMILIES);
        run_shipped(
            include_str!("../../../shipped/skills/commission/workflows/preservation.js"),
            json!({"baseline": "Notes are kept.", "candidate": "Notes are kept for a year."}),
            &two_readers(),
            move |request: &AgentCallRequest| {
                let label = request.label.as_deref().unwrap_or_default();
                let output = if lost.iter().any(|prefix| label.starts_with(prefix)) {
                    no_valid_reply()
                } else if label.starts_with("blind:") {
                    Ok(json!({
                        "coverage": "both texts", "intent_protected": [], "concerns": [],
                        "new_claims": [{
                            "claim": "notes last a year", "kind": "constraint", "where": "README",
                            "candidate_evidence": "for a year", "builder_effect": "deletes them",
                        }],
                        "rejected_concerns": [], "insufficient_evidence": [],
                    }))
                } else {
                    Ok(json!({
                        "adjudications": [], "additional_issues": [], "record_concerns": "",
                        "claim_adjudications": [{
                            "claim": "notes last a year", "verdict": "unsettled-addition",
                            "collision": "", "confidence": "high", "basis": "no record",
                            "recommended_action": "ask",
                        }],
                    }))
                };
                Scripted {
                    output: Some(output),
                    answered_by: answered_by(request),
                }
            },
        )
        .await
    }

    #[tokio::test(flavor = "current_thread")]
    async fn shipped_preservation_claims_a_second_family_only_for_what_both_answered() {
        // The second reader answered on the claims, and never on what the
        // candidate lost.
        let output = preservation(&["adjudicate:second"]).await;
        assert_eq!(output["readers"]["second"]["family"], "claude");
        assert_eq!(output["cross_family"], false, "{output}");
        assert_eq!(
            output["gaps"],
            json!([{"reader": "second", "call": "adjudicate:0"}])
        );

        let output = preservation(&[]).await;
        assert_eq!(output["cross_family"], true, "{output}");
        assert_eq!(output["gaps"], json!([]));
        assert_eq!(output["blind_findings"][0]["family"], "gpt");
        assert_eq!(output["blind_findings"][1]["family"], "claude");
        assert_eq!(
            output["adjudications"][1]["claim_adjudications"][0]["family"],
            "claude"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn shipped_estate_workflow_projects_its_build_timeout_pin() {
        let host = Arc::new(SurfaceHost::new());
        host.agent_outputs.lock().unwrap().extend([
            Ok(json!({
                "admission": "ok",
                "restatement": "prove the estate",
                "journeys": "exercise the real consumer",
                "disputes": "",
            })),
            Ok(json!("estate built")),
        ]);
        let source = include_str!("../../../shipped/skills/assembly/workflows/estate-unit.js");
        let hold_start = source
            .find("const runHold = async")
            .expect("shipped hold function");
        let hold_end = source[hold_start..]
            .find("\n\n// ---------------------------------------------------------------- restate")
            .map(|offset| hold_start + offset)
            .expect("end of shipped hold function");
        let verify_start = source
            .find("\n\n// ---------------------------------------------------------------- verify")
            .expect("shipped verify stage");
        let source = format!(
            "{}const runHold = async () => ({{ verdict: 'accept' }});{}\nreturn report;",
            &source[..hold_start],
            &source[hold_end..verify_start]
        );
        WorkflowEngine::new(EngineLimits::default())
            .execute_with_models(
                &source,
                r#"{
                    "briefPath":"brief.md","worktree":".",
                    "commissionPath":"commission.md","verificationPath":"VERIFICATION.md",
                    "unitDir":"unit","mergePolicy":"direct-merge",
                    "annexeConfigPath":"config.toml","proofMode":"mutation"
                }"#,
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
                &role_models(&[("builder", Some("estate-builder")), ("verifier", None)]),
            )
            .await
            .expect("shipped workflow through build stage");

        let requests = host.agent_requests.lock().unwrap();
        assert_eq!(requests[1].label.as_deref(), Some("build"));
        assert_eq!(requests[1].timeout_ms, Some(14_400_000));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn agent_calls_carry_call_scoped_context_composition_options() {
        let host = Arc::new(SurfaceHost::new());
        WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"
                await agent("inspect", {
                    agent: "worker",
                    elements: ["current-work", "constraints"],
                    variables: { owner: "dispatch-owner" },
                    assembly: "focused"
                });
                return null;
                "#,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("composition options run");

        let requests = host.agent_requests.lock().unwrap();
        assert_eq!(
            requests[0].elements.as_deref(),
            Some(["current-work".to_string(), "constraints".to_string()].as_slice())
        );
        assert_eq!(
            requests[0]
                .variables
                .as_ref()
                .and_then(|values| values.get("owner"))
                .map(String::as_str),
            Some("dispatch-owner")
        );
        assert_eq!(requests[0].assembly.as_deref(), Some("focused"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn pipeline_runs_stages_per_item_and_collapses_failures_to_null() {
        let host = Arc::new(SurfaceHost::new());
        // Stage-1 calls are made in item order (the map runs synchronously to
        // its first await), so the scripted queue maps: one → ok, two → fail,
        // three → ok.
        host.agent_outputs.lock().unwrap().extend([
            Ok(json!("one-gathered")),
            Err("provider unavailable".into()),
            Ok(json!("three-gathered")),
        ]);
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"
                const results = await pipeline(
                    ["one", "two", "three"],
                    (item) => agent(`gather ${item}`, { agent: "gatherer" }),
                    // A pure second stage pins per-item chaining positionally:
                    // it sees the SAME item's stage-1 value plus the original
                    // item and index.
                    (previous, item, index) => `${previous}|${item}|${index}`,
                );
                return results;
                "#,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("pipeline run");
        // Exact positional assertion: ordering preserved, the failed item is
        // null at its own slot with its later stage skipped, and each
        // survivor's stage 2 received its own stage-1 output.
        assert_eq!(
            serde_json::from_str::<Value>(&output).expect("output"),
            json!(["one-gathered|one|0", null, "three-gathered|three|2"])
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn pipeline_preserves_identified_schema_exhaustion_and_skips_later_stages() {
        let host = Arc::new(SurfaceHost::new());
        host.agent_outputs
            .lock()
            .unwrap()
            .push_back(Err(WorkflowHostError::SchemaExhausted {
                host_reference: None,
                message: "SchemaExhaustedError: no valid object".into(),
            }));
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"
                let laterStageRan = false;
                const results = await pipeline(
                    ["source"],
                    () => agent("gather", {
                        identity: true,
                        label: "schema leg",
                        phase: "research",
                        schema: { type: "object" },
                    }),
                    () => {
                        laterStageRan = true;
                        return "overwritten";
                    },
                );
                return { results, laterStageRan };
                "#,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("pipeline schema collapse");

        assert_eq!(
            serde_json::from_str::<Value>(&output).expect("output"),
            json!({
                "results": [{
                    "label": "schema leg",
                    "phase": "research",
                    "output": null,
                    "failure": {"message": "SchemaExhaustedError: no valid object"},
                    "answeredBy": null,
                }],
                "laterStageRan": false,
            })
        );
        assert_eq!(host.agent_requests.lock().unwrap().len(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn pipeline_preserves_identified_empty_output_and_skips_later_stages() {
        let host = Arc::new(SurfaceHost::new());
        host.agent_outputs.lock().unwrap().push_back(Ok(json!("")));
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"
                let laterStageRan = false;
                const results = await pipeline(
                    ["source"],
                    () => agent("gather", {
                        identity: true,
                        label: "empty leg",
                        phase: "research",
                    }),
                    () => {
                        laterStageRan = true;
                        return "overwritten";
                    },
                );
                return { results, laterStageRan };
                "#,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("pipeline collapse");

        assert_eq!(
            serde_json::from_str::<Value>(&output).expect("output"),
            json!({
                "results": [{
                    "label": "empty leg",
                    "phase": "research",
                    "output": null,
                    "failure": {"message": "agent returned empty output"},
                    "answeredBy": null,
                }],
                "laterStageRan": false,
            })
        );
        assert_eq!(host.agent_requests.lock().unwrap().len(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn pipeline_continues_after_unmarked_output_matching_identified_failure_shape() {
        let host = Arc::new(SurfaceHost::new());
        host.agent_outputs.lock().unwrap().push_back(Ok(json!({
            "label": "domain label",
            "phase": "domain phase",
            "output": "domain output",
            "failure": {"message": "domain failure"},
        })));
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"
                let laterStageRan = false;
                const results = await pipeline(
                    ["source"],
                    () => agent("gather"),
                    (previous) => {
                        laterStageRan = true;
                        return { continuedWith: previous.output };
                    },
                );
                return { results, laterStageRan };
                "#,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("pipeline result");

        assert_eq!(
            serde_json::from_str::<Value>(&output).expect("output"),
            json!({
                "results": [{"continuedWith": "domain output"}],
                "laterStageRan": true,
            })
        );
        assert_eq!(host.agent_requests.lock().unwrap().len(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn agent_start_surfaces_the_continuation_token_and_the_session_option_returns_it() {
        let host = Arc::new(SurfaceHost::new());
        host.agent_outputs
            .lock()
            .unwrap()
            .extend([Ok(json!("restated")), Ok(json!("worked"))]);
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"
                const worker = agentStart("restate the brief", { agent: "worker" });
                const before = worker.session;
                await worker.result;
                // The same worker session does the work: pass the token back.
                const value = await agent("proceed", { agent: "worker", session: worker.session });
                return { before, token: worker.session, value };
                "#,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("continuity run");
        let value: Value = serde_json::from_str(&output).expect("output");
        // No token before completion; the host's identity after.
        assert_eq!(value["before"], Value::Null);
        assert_eq!(
            value["token"],
            json!({
                "session_id": uuid::Uuid::from_u128(0xA),
                "thread_id": uuid::Uuid::from_u128(0xB),
            })
        );
        assert_eq!(value["value"], "worked");
        // The continuation reached the host typed, not as loose JSON.
        let requests = host.agent_requests.lock().unwrap();
        assert_eq!(requests[0].session, None);
        assert_eq!(
            requests[1].session,
            Some(crate::AgentSessionRef {
                session_id: uuid::Uuid::from_u128(0xA),
                thread_id: uuid::Uuid::from_u128(0xB),
            })
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn events_post_gate_and_deliver_through_the_host() {
        let host = Arc::new(SurfaceHost {
            gate_verdict: json!({
                "wake": true,
                "reasoning": "a pipeline settled with evidence attached",
                "events": [{"seq": 1, "kind": "completion", "payload": {"worker": "w1"}}],
                "read_up_to_seq": 1,
            }),
            ..SurfaceHost::new()
        });
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"
                await postEvent("worker.completion", { worker: "w1" });
                const verdict = await gate({ criteria: "wake when any pipeline settles" });
                if (verdict.wake) {
                    // The wake happens here (an agent call in a real run);
                    // events are stamped delivered only once carried.
                    await deliverEvents(verdict.read_up_to_seq);
                }
                return verdict;
                "#,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("events run");
        let verdict: Value = serde_json::from_str(&output).expect("verdict");
        assert_eq!(verdict["wake"], true);
        assert_eq!(verdict["read_up_to_seq"], 1);
        let posts = host.event_posts.lock().unwrap();
        assert_eq!(posts.len(), 1);
        assert_eq!(posts[0].kind, "worker.completion");
        assert_eq!(posts[0].payload, json!({"worker": "w1"}));
        assert_eq!(
            host.gate_requests.lock().unwrap()[0].criteria,
            "wake when any pipeline settles"
        );
        assert_eq!(
            host.event_deliveries.lock().unwrap().as_slice(),
            [EventDelivery::Through { up_to_seq: 1 }]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn await_event_exposes_typed_kinds_and_returns_the_host_event() {
        let host = Arc::new(SurfaceHost::new());
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"return await awaitEvent({ kinds: ["operator.decision", "device.reply"] });"#,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("await event");
        assert_eq!(
            serde_json::from_str::<Value>(&output).unwrap()["kind"],
            "operator.decision"
        );
        assert_eq!(
            host.awaited_events.lock().unwrap()[0].kinds,
            ["operator.decision", "device.reply"]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn wait_wakes_on_completion_before_the_timer() {
        let host = Arc::new(SurfaceHost::new());
        host.agent_outputs
            .lock()
            .unwrap()
            .extend([Ok(json!("done"))]);
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"
                const child = agentStart("work", { agent: "lead" });
                const wake = await wait({ watches: [child], timerMs: 60000 });
                return { wake: wake.wake, value: wake.value ?? null };
                "#,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("wait run");
        assert_eq!(
            serde_json::from_str::<Value>(&output).unwrap(),
            json!({"wake": "completion", "value": "done"})
        );
        // The timer leg was armed through the host (journalled), even though
        // the completion won the race.
        assert_eq!(host.timer_calls.lock().unwrap().as_slice(), [60000]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn wait_falls_back_to_the_timer_when_no_watch_completes() {
        let slow = Arc::new(SurfaceHost {
            agent_delay_ms: 5000,
            ..SurfaceHost::new()
        });
        slow.agent_outputs
            .lock()
            .unwrap()
            .extend([Ok(json!("slow"))]);
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"
                const child = agentStart("work", { agent: "lead" });
                const wake = await wait({ watches: [child], timerMs: 20 });
                return wake.wake;
                "#,
                "null",
                CancellationToken::new(),
                Some(slow as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("timer run");
        assert_eq!(serde_json::from_str::<Value>(&output).unwrap(), "timer");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn composition_reaches_the_host_only_when_granted() {
        let host = Arc::new(SurfaceHost {
            workflow_output: json!({"synthesis": "ready"}),
            ..SurfaceHost::new()
        });
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"return await workflow("gather-sources", { topic: "cast iron" });"#,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities {
                    delivery: false,
                    composition: true,
                    ..ScriptCapabilities::default()
                },
            )
            .await
            .expect("composed run");
        assert_eq!(
            serde_json::from_str::<Value>(&output).unwrap(),
            json!({"synthesis": "ready"})
        );
        {
            let calls = host.workflow_calls.lock().unwrap();
            assert_eq!(calls[0].name, "gather-sources");
            assert_eq!(calls[0].args, json!({"topic": "cast iron"}));
        }

        // Without the capability the global is simply absent — a child run
        // cannot compose, which is what bounds nesting to one level.
        let ungranted = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                "return typeof workflow;",
                "null",
                CancellationToken::new(),
                Some(Arc::new(SurfaceHost::new()) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("ungranted run");
        assert_eq!(
            serde_json::from_str::<Value>(&ungranted).unwrap(),
            "undefined"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn captured_sources_are_exposed_only_when_granted() {
        let host = Arc::new(SurfaceHost {
            captured_sources: json!({
                "sources": [{"url": "https://example.test/source", "observation_id": "obs-1"}]
            }),
            ..SurfaceHost::new()
        });
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                "return await capturedSources();",
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities {
                    captured_sources: true,
                    ..ScriptCapabilities::default()
                },
            )
            .await
            .expect("captured sources run");
        assert_eq!(
            serde_json::from_str::<Value>(&output).unwrap(),
            json!({"sources": [{"url": "https://example.test/source", "observation_id": "obs-1"}]})
        );

        let ungranted = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                "return typeof capturedSources;",
                "null",
                CancellationToken::new(),
                Some(host as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("ungranted run");
        assert_eq!(
            serde_json::from_str::<Value>(&ungranted).unwrap(),
            "undefined"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_watched_calls_failure_is_reported_as_its_wake_not_a_crash() {
        let host = Arc::new(SurfaceHost::new());
        host.agent_outputs
            .lock()
            .unwrap()
            .extend([Err("BudgetExceededError: token limit reached".into())]);
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"
                const child = agentStart("work", { agent: "lead" });
                const wake = await wait({ watches: [child], timerMs: 60000 });
                return { wake: wake.wake, errorName: wake.error ? wake.error.name : null };
                "#,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("failure wake run");
        assert_eq!(
            serde_json::from_str::<Value>(&output).unwrap(),
            json!({"wake": "completion", "errorName": "BudgetExceededError"})
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn caged_context_exposes_no_ambient_time_io_or_randomness() {
        let engine = WorkflowEngine::new(EngineLimits::default());
        let result = engine
            .execute(
                r#"
                let randomError = null;
                if (typeof Math !== "undefined") {
                    try { Math.random(); } catch (error) { randomError = error.message; }
                }
                return {
                    date: typeof Date,
                    eval: typeof eval,
                    performance: typeof performance,
                    fetch: typeof fetch,
                    timeout: typeof setTimeout,
                    process: typeof process,
                    randomError,
                };
                "#,
                CancellationToken::new(),
            )
            .await
            .expect("caged script should run");

        let value: serde_json::Value = serde_json::from_str(&result).expect("JSON result");
        assert_eq!(value["date"], "undefined");
        assert_eq!(
            value["eval"], "function",
            "eval is language, not capability: it stays"
        );
        assert_eq!(value["performance"], "undefined");
        assert_eq!(value["fetch"], "undefined");
        assert_eq!(value["timeout"], "undefined");
        assert_eq!(value["process"], "undefined");
        assert!(
            value["randomError"].is_null()
                || value["randomError"]
                    .as_str()
                    .is_some_and(|message| { message.contains("Math.random is not available") })
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancellation_interrupts_a_runaway_script() {
        let engine = WorkflowEngine::new(EngineLimits::default());
        let cancellation = CancellationToken::new();
        cancellation.cancel();

        let result = engine.execute("while (true) {}", cancellation).await;
        assert!(matches!(result, Err(WorkflowEngineError::Cancelled)));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancellation_interrupts_a_suspended_host_call() {
        let mut host = SurfaceHost::new();
        host.timer_settles = false;
        let cancellation = CancellationToken::new();
        let engine = WorkflowEngine::new(EngineLimits::default());
        let execution = engine.execute_hosted(
            "return await wait({ timerMs: 120_000 });",
            "null",
            cancellation.clone(),
            Some(Arc::new(host)),
            ScriptCapabilities::default(),
        );

        tokio::pin!(execution);
        tokio::select! {
            result = &mut execution => panic!("host call settled before cancellation: {result:?}"),
            () = tokio::time::sleep(std::time::Duration::from_millis(20)) => {}
        }
        cancellation.cancel();

        let result = tokio::time::timeout(std::time::Duration::from_millis(100), execution)
            .await
            .expect("cancellation releases a suspended host call");
        assert!(matches!(result, Err(WorkflowEngineError::Cancelled)));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn memory_limit_stops_an_allocation_bomb() {
        let engine = WorkflowEngine::new(EngineLimits {
            memory_bytes: 8 * 1024 * 1024,
            continuous_execution: Duration::from_secs(30),
        });
        let result = engine
            .execute(
                "const values=[]; while (true) { values.push(new Array(10000).fill(1)); }",
                CancellationToken::new(),
            )
            .await;
        assert!(
            matches!(
                result,
                Err(WorkflowEngineError::Terminated(Termination::HeapLimit))
            ),
            "{result:?}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reviewed_content_is_the_only_value_delivered() {
        let host = Arc::new(FakeHost {
            outputs: Mutex::new(VecDeque::from([
                json!("unchecked draft"),
                json!({"approved": true, "reasons": "corrected", "approved_content": "reviewed copy"}),
            ])),
            deliveries: Mutex::new(Vec::new()),
            records: Mutex::new(Vec::new()),
            spent: 0,
            remaining: None,
        });
        let engine = WorkflowEngine::new(EngineLimits::default());
        let output = engine.execute_hosted(
            r#"
            const draft = await agent(args.brief, { agent: "writer" });
            const verdict = await agent(`Review: ${draft}`, { agent: "reviewer", schema: { type: "object" } });
            if (verdict && verdict.approved && verdict.approved_content) {
                const receipt = await deliver({ content: verdict.approved_content });
                return { posted: true, receipt };
            }
            return { posted: false };
            "#,
            r#"{"brief":"write"}"#,
            CancellationToken::new(),
            Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
            ScriptCapabilities { delivery: true, composition: false, ..ScriptCapabilities::default() },
        ).await.expect("composition");

        assert_eq!(
            serde_json::from_str::<Value>(&output).expect("output")["posted"],
            true
        );
        let deliveries = host.deliveries.lock().expect("deliveries");
        assert_eq!(deliveries.len(), 1);
        assert_eq!(deliveries[0].content, "reviewed copy");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn rejection_and_missing_grant_cannot_deliver() {
        let host = Arc::new(FakeHost {
            outputs: Mutex::new(VecDeque::from([
                json!("draft"),
                json!({"approved": false, "reasons": "mistake"}),
            ])),
            deliveries: Mutex::new(Vec::new()),
            records: Mutex::new(Vec::new()),
            spent: 0,
            remaining: None,
        });
        let engine = WorkflowEngine::new(EngineLimits::default());
        let output = engine
            .execute_hosted(
                r#"
            const draft = await agent("write", { agent: "writer" });
            const verdict = await agent(draft, { agent: "reviewer" });
            return { posted: false, deliverType: typeof deliver, approved: verdict.approved };
            "#,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("composition");
        let output: Value = serde_json::from_str(&output).expect("output");
        assert_eq!(output["deliverType"], "undefined");
        assert!(host.deliveries.lock().expect("deliveries").is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn parallel_fans_agent_calls_out_concurrently() {
        let host = Arc::new(ConcurrentHost {
            active: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
        });
        WorkflowEngine::new(EngineLimits::default()).execute_hosted("return await parallel([() => agent('a',{agent:'one'}), () => agent('b',{agent:'two'})]);","null",CancellationToken::new(),Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),ScriptCapabilities::default()).await.expect("parallel run");
        assert_eq!(host.peak.load(Ordering::SeqCst), 2);
    }

    /// A small write → review → deliver script: the delivery capability
    /// fires only on the reviewer's acceptance, and only with the reviewed
    /// text.
    const WRITE_REVIEW_DELIVER: &str = r#"
const draft = await agent(args.writerPrompt, {
  agent: args.writerAgent,
  label: "Write draft",
});

const review = await agent(
  `Review the draft below. Return JSON with {"accepted": boolean, "content": string}.\n\n${draft}`,
  {
    agent: args.reviewerAgent,
    label: "Review draft",
    schema: {
      type: "object",
      required: ["accepted", "content"],
      properties: {
        accepted: { type: "boolean" },
        content: { type: "string" },
      },
      additionalProperties: false,
    },
  },
);

if (!review.accepted) {
  throw new Error("Reviewer rejected the draft");
}

await deliver({ content: review.content }, { target: args.deliveryTarget });
return review.content;
"#;

    #[tokio::test(flavor = "current_thread")]
    async fn write_review_deliver_script_posts_reviewed_content() {
        let host = Arc::new(FakeHost {
            outputs: Mutex::new(VecDeque::from([
                json!("unchecked draft"),
                json!({"accepted": true, "content": "reviewed copy"}),
            ])),
            deliveries: Mutex::new(Vec::new()),
            records: Mutex::new(Vec::new()),
            spent: 2,
            remaining: Some(8),
        });
        let source = WRITE_REVIEW_DELIVER;
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                source,
                r#"{"writerPrompt":"draft","writerAgent":"writer","reviewerAgent":"reviewer","deliveryTarget":"public"}"#,
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities { delivery: true, composition: false, ..ScriptCapabilities::default() },
            )
            .await
            .expect("write-review-deliver script runs");

        assert_eq!(
            serde_json::from_str::<Value>(&output).unwrap(),
            "reviewed copy"
        );
        let deliveries = host.deliveries.lock().expect("deliveries");
        assert_eq!(deliveries.len(), 1);
        assert_eq!(deliveries[0].content, "reviewed copy");
        assert_eq!(deliveries[0].target.as_deref(), Some("public"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn write_review_deliver_script_does_not_post_rejection() {
        let host = Arc::new(FakeHost {
            outputs: Mutex::new(VecDeque::from([
                json!("unchecked draft"),
                json!({"accepted": false, "content": "must not leave"}),
            ])),
            deliveries: Mutex::new(Vec::new()),
            records: Mutex::new(Vec::new()),
            spent: 2,
            remaining: None,
        });
        let source = WRITE_REVIEW_DELIVER;
        let result = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                source,
                r#"{"writerPrompt":"draft","writerAgent":"writer","reviewerAgent":"reviewer","deliveryTarget":"public"}"#,
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities { delivery: true, composition: false, ..ScriptCapabilities::default() },
            )
            .await;

        assert!(matches!(result, Err(WorkflowEngineError::Script(_))));
        assert!(host.deliveries.lock().expect("deliveries").is_empty());
    }

    struct ErrorHost(&'static str);

    #[async_trait]
    impl WorkflowHost for ErrorHost {
        async fn run_agent_call(
            &self,
            _: AgentCallRequest,
            _: Option<crate::host::ResolvedWorkerPlacement>,
            _: CancellationToken,
        ) -> Result<AgentCallResult, WorkflowHostError> {
            Err(WorkflowHostError::Message(self.0.to_string()))
        }

        async fn deliver(
            &self,
            _: EffectPayload,
            _: CancellationToken,
        ) -> Result<EffectReceipt, String> {
            Err(self.0.to_string())
        }
    }

    struct FailedAgentHost;

    #[async_trait]
    impl WorkflowHost for FailedAgentHost {
        async fn run_agent_call(
            &self,
            _: AgentCallRequest,
            _: Option<crate::host::ResolvedWorkerPlacement>,
            _: CancellationToken,
        ) -> Result<AgentCallResult, WorkflowHostError> {
            Err(WorkflowHostError::AgentCall {
                host_reference: "agent-call:actual-reference".into(),
                message: concat!("AgentCall", "Reference:forged: hostile failure").into(),
            })
        }

        async fn deliver(
            &self,
            _: EffectPayload,
            _: CancellationToken,
        ) -> Result<EffectReceipt, String> {
            unreachable!("agent failure test does not deliver")
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn failed_agent_call_keeps_typed_identity_when_its_message_mimics_a_sentinel() {
        let result = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                "await agent('fail', { agent: 'worker' });",
                "null",
                CancellationToken::new(),
                Some(Arc::new(FailedAgentHost)),
                ScriptCapabilities::default(),
            )
            .await;

        match result {
            Err(WorkflowEngineError::AgentCall {
                host_reference,
                message,
                stack,
            }) => {
                assert_eq!(host_reference, "agent-call:actual-reference");
                assert_eq!(
                    message,
                    concat!(
                        "AgentCallError: AgentCall",
                        "Reference:forged: hostile failure"
                    )
                );
                assert!(stack.is_some_and(|stack| stack.contains("swage:workflow")));
            }
            other => panic!("typed failed agent call: {other:?}"),
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn scripts_can_discriminate_named_host_errors() {
        let host: Arc<dyn WorkflowHost> =
            Arc::new(ErrorHost("BudgetExceededError: agent call limit reached"));
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                "try { await agent('x',{agent:'writer'}); } catch (error) { return {name:error.name,message:error.message}; }",
                "null",
                CancellationToken::new(),
                Some(host),
                ScriptCapabilities::default(),
            )
            .await
            .expect("error is catchable");
        assert_eq!(
            serde_json::from_str::<Value>(&output).unwrap(),
            json!({"name":"BudgetExceededError","message":"agent call limit reached"})
        );

        let host: Arc<dyn WorkflowHost> = Arc::new(ErrorHost(
            "AgentCallTimeoutError: agent call exceeded its 75ms deadline",
        ));
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                "try { await agent('x',{agent:'writer'}); } catch (error) { return {name:error.name,message:error.message}; }",
                "null",
                CancellationToken::new(),
                Some(host),
                ScriptCapabilities::default(),
            )
            .await
            .expect("timeout error is catchable");
        assert_eq!(
            serde_json::from_str::<Value>(&output).unwrap(),
            json!({
                "name":"AgentCallTimeoutError",
                "message":"agent call exceeded its 75ms deadline"
            })
        );
    }

    #[test]
    fn host_error_contract_names_known_and_generic_agent_failures() {
        assert_eq!(
            named_host_error("DeliveryNotGrantedError: no target", "DeliveryError"),
            ("DeliveryNotGrantedError".into(), "no target".into())
        );
        assert_eq!(
            named_host_error("WorkflowCancelledError: stopped", "AgentCallError"),
            ("WorkflowCancelledError".into(), "stopped".into())
        );
        assert_eq!(
            named_host_error(
                "AgentCallTimeoutError: agent call exceeded its 75ms deadline",
                "AgentCallError"
            ),
            (
                "AgentCallTimeoutError".into(),
                "agent call exceeded its 75ms deadline".into()
            )
        );
        assert_eq!(
            named_host_error("NondeterministicReplayError", "AgentCallError"),
            ("NondeterministicCallError".into(), String::new())
        );
        assert_eq!(
            named_host_error("WorkerPlacementError: denied", "AgentCallError"),
            ("WorkerPlacementError".into(), "denied".into())
        );
        assert_eq!(
            named_host_error("provider unavailable", "AgentCallError"),
            ("AgentCallError".into(), "provider unavailable".into())
        );
        assert_eq!(
            named_host_error("AgentCallError: provider unavailable", "AgentCallError"),
            ("AgentCallError".into(), "provider unavailable".into())
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn empty_schemaless_agent_output_is_a_named_error() {
        let host = Arc::new(FakeHost {
            outputs: Mutex::new(VecDeque::from([json!("  ")])),
            deliveries: Mutex::new(Vec::new()),
            records: Mutex::new(Vec::new()),
            spent: 0,
            remaining: Some(10),
        });
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                "try { await agent('x',{agent:'writer'}); } catch (error) { return error.name; }",
                "null",
                CancellationToken::new(),
                Some(host as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("empty output is catchable");
        assert_eq!(
            serde_json::from_str::<Value>(&output).unwrap(),
            "EmptyAgentOutputError"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn host_calls_refuse_text_sliced_through_an_emoji() {
        let host = Arc::new(FakeHost {
            outputs: Mutex::new(VecDeque::from([json!("unused agent output")])),
            deliveries: Mutex::new(Vec::new()),
            records: Mutex::new(Vec::new()),
            spent: 0,
            remaining: None,
        });
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                r#"
                const half = "😀".slice(0, 1);
                const errors = {};
                try { log(half); }
                catch (error) { errors.log = [error.name, error.message]; }
                try { await agent(half); }
                catch (error) { errors.agent = [error.name, error.message]; }
                log("😀");
                return errors;
                "#,
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("the script can catch the two refusals");
        let errors: Value = serde_json::from_str(&output).unwrap();
        for call in ["log", "agent"] {
            let error = errors.get(call).expect("the call was refused");
            assert_eq!(error[0], "HostArgumentsError");
            assert!(
                error[1]
                    .as_str()
                    .is_some_and(|message| message
                        .contains(&format!("could not read arguments for '{call}'"))),
                "{errors}"
            );
        }
        assert_eq!(*host.records.lock().unwrap(), [("log".into(), "😀".into())]);
        assert_eq!(host.outputs.lock().unwrap().len(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn budget_reads_and_parallel_failures_use_host_state_and_journal_log() {
        let host = Arc::new(FakeHost {
            outputs: Mutex::new(VecDeque::new()),
            deliveries: Mutex::new(Vec::new()),
            records: Mutex::new(Vec::new()),
            spent: 7,
            remaining: Some(13),
        });
        let output = WorkflowEngine::new(EngineLimits::default())
            .execute_hosted(
                "const values=await parallel([()=>{throw new Error('nope')}]); return {values,spent:budget.spent(),remaining:budget.remaining()};",
                "null",
                CancellationToken::new(),
                Some(Arc::clone(&host) as Arc<dyn WorkflowHost>),
                ScriptCapabilities::default(),
            )
            .await
            .expect("budget surface");
        assert_eq!(
            serde_json::from_str::<Value>(&output).unwrap(),
            json!({"values":[null],"spent":7,"remaining":13})
        );
        assert!(host.records.lock().unwrap().iter().any(|(kind, message)| {
            kind == "log" && message.contains("parallel thunk 0 failed: Error: nope")
        }));
    }
}
