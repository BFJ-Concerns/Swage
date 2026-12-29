//! Administrator commands run on the gateway or one SSH destination.
//! Their login is resolved here, outside the agent's program environment.

pub(crate) mod definition;
mod execution;
mod target;

use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use swage_core::ToolError;
use swage_protocol::client::resource::{AdministratorCommand, Resource, ResourceItem, Standing};
use swage_storage::SecretRecord;
use swage_tool::context::ToolContext;
use swage_tool::session_policy::CallEffect;

use self::definition::NAME;
use super::Tool;
use crate::state::AppState;
use crate::turn::NamingCall;

pub(crate) struct AdministratorTool {
    cap: usize,
}

impl AdministratorTool {
    pub(crate) fn new(config: &swage_config::ToolConfig) -> Self {
        Self {
            cap: config.max_output_bytes,
        }
    }
}

fn invalid(message: impl Into<String>) -> ToolError {
    ToolError::InvalidParameters {
        name: NAME.into(),
        message: message.into(),
    }
}

fn failed(message: impl Into<String>) -> ToolError {
    ToolError::ExecutionFailed {
        name: NAME.into(),
        message: message.into(),
    }
    .before_execution()
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    command: Option<Vec<String>>,
    script: Option<String>,
    machine: Option<String>,
    login: Option<String>,
    timeout_secs: Option<u64>,
}

enum Purpose {
    Schedule,
    Execute,
}

impl Request {
    fn read(params: &Value) -> Result<Self, ToolError> {
        let request: Self = serde_json::from_value(params.clone())
            .map_err(|_| invalid("Invalid administrator command arguments."))?;
        if params.get("command").is_some() == params.get("script").is_some() {
            return Err(invalid("Expected one command or script."));
        }
        let path = match (&request.command, &request.script) {
            (Some(argv), None) if !argv.is_empty() && argv.iter().all(|s| !s.contains('\0')) => {
                &argv[0]
            }
            (None, Some(path)) if !path.contains('\0') => path,
            _ => return Err(invalid("Expected one command or script.")),
        };
        if !path.starts_with('/') {
            return Err(invalid("The command or script needs an absolute path."));
        }
        if params.get("machine").is_some()
            && !request
                .machine
                .as_deref()
                .is_some_and(target::valid_destination)
        {
            return Err(invalid("Invalid SSH destination."));
        }
        if params.get("login").is_some()
            && request
                .login
                .as_deref()
                .and_then(|login| login.strip_prefix("login:"))
                .is_none_or(|name| name.trim().is_empty())
        {
            return Err(invalid("Invalid password login name."));
        }
        swage_sandbox::tool_timeout(params, NAME, Duration::ZERO)?;
        Ok(request)
    }

    async fn password(&self, state: &AppState) -> Result<Option<SecretRecord>, ToolError> {
        let Some(login) = &self.login else {
            return Ok(None);
        };
        let logins = state
            .secret_manager
            .usable_logins()
            .await
            .map_err(|_| failed("The list of logins could not be read."))?;
        let name = crate::login::name_asked_for(login);
        let record = crate::login::named(&logins, name).map_err(|none| invalid(none.says(name)))?;
        if record.material_kind != "password" {
            return Err(invalid("This login is not a password."));
        }
        Ok(Some(record.clone()))
    }

    async fn resolve(&self, state: &AppState, purpose: Purpose) -> Result<Resource, ToolError> {
        let password = self.password(state).await?;
        let mut call = AdministratorCommand {
            destination: self.machine.clone(),
            login: password.as_ref().map(|record| record.name.clone()),
            login_id: password.as_ref().map(|record| record.id),
            times_marked: password.as_ref().map(|record| record.times_marked),
            command: self.command.clone().unwrap_or_default(),
            script: self.script.clone(),
            digest: None,
        };
        // A declaration asks for every run. There is no single call to
        // approve instead, so refuse it before saving or editing the schedule.
        if matches!(purpose, Purpose::Schedule) {
            let secrets = state.storage.registered_secret_values();
            if call.mask_arguments(|text| secrets.mask(text)) {
                return Err(invalid(
                    "Swage would hide part of this administrator command as a stored secret, \
                     so it cannot remember permission for it. The schedule was not changed.",
                ));
            }
        }
        call.digest = target::script_digest(self, purpose).await?;
        Ok(Resource::here(ResourceItem::AdministratorCommand {
            call: Box::new(call),
        }))
    }
}

/// Resolve the same identities as a live call without fetching any password
/// or executing the declared work.
pub(crate) async fn declaration(state: &AppState, params: &Value) -> Result<Resource, ToolError> {
    Request::read(params)?
        .resolve(state, Purpose::Schedule)
        .await
}

#[async_trait]
impl Tool for AdministratorTool {
    fn name(&self) -> &str {
        NAME
    }
    fn description(&self) -> &str {
        definition::DESCRIPTION
    }
    fn parameters(&self) -> Value {
        definition::parameters()
    }
    fn requires_device_execution(&self) -> bool {
        true
    }
    fn effect(&self, _: &Value) -> CallEffect {
        CallEffect::Run
    }
    fn validate_call(&self, params: &Value) -> Result<(), ToolError> {
        Request::read(params).map(drop)
    }
    fn execution_outcome(
        &self,
        result: &Value,
    ) -> swage_protocol::client::conversation::ToolExecution {
        use swage_protocol::client::conversation::{ToolCompletion, ToolExecutionStage};
        let mut outcome = super::program_outcome(result);
        match result["termination"].as_str() {
            Some("ending" | "unconfirmed") => {
                outcome.stage = ToolExecutionStage::Started;
                outcome.completion = ToolCompletion::Unknown;
            }
            Some("ended") => {
                outcome.stage = ToolExecutionStage::Finished;
                outcome.completion = ToolCompletion::Confirmed;
            }
            _ => {}
        }
        outcome
    }

    async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        let request = Request::read(&params)?;
        let outside = "An administrator command needs a live turn.";
        let gateway = super::require_gateway_context(ctx, NAME, outside)?;
        let access = gateway.turn_access().ok_or_else(|| failed(outside))?;
        let state = gateway.app_state().ok_or_else(|| failed(outside))?;
        let resource = request.resolve(state, Purpose::Execute).await?;
        let call = NamingCall {
            tool: self,
            arguments: &params,
            ctx,
            here: true,
        };
        let once = access.administrator_command(&resource, call).await?;
        let ResourceItem::AdministratorCommand { call: approved } = &resource.item else {
            unreachable!()
        };
        let AdministratorCommand {
            login_id,
            times_marked,
            digest,
            ..
        } = approved.as_ref();

        let session = ctx.session_id().parse().ok();
        let password = if let Some(id) = login_id {
            let read = state
                .secret_manager
                .login_value(*id, session)
                .await
                .map_err(|_| failed("The password could not be read."))?;
            // Unlocking an external password store may take time. The same
            // name may now belong to another login, or no longer be usable.
            let current = request
                .password(state)
                .await?
                .ok_or_else(|| failed(outside))?;
            if current.id != *id
                || current.updated_at != read.record.updated_at
                || Some(current.times_marked) != *times_marked
            {
                return Err(failed("The login changed before the command could start."));
            }
            Some(read)
        } else {
            None
        };
        match access.now().await.standing(&resource) {
            Standing::Has | Standing::CanTake => {}
            Standing::MustAsk if once => {}
            _ => return Err(failed("Permission changed before the command could start.")),
        }
        let mut process = target::command(&request, digest.as_deref())?;
        let control = target::private_input(
            &mut process,
            password.as_ref().map(|login| login.value.as_str()),
        )?;
        if let Some(password) = password {
            state
                .secret_manager
                .record_given(
                    &password.record,
                    session,
                    crate::secret::Given::Value,
                    json!({"by": NAME, "turn_id": ctx.turn_id(), "call_id": ctx.call_id(),
                       "machine": request.machine, "observed_at": password.observed_at}),
                )
                .await
                .map_err(|_| failed("The use of the password could not be recorded."))?;
        }
        execution::run(process, control, &request, self.cap, ctx).await
    }
}

#[cfg(test)]
mod tests;
