//! The logins among what a turn may use, and a program of the turn fetching
//! one (`crate::login`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use swage_core::{GatewayError, SandboxError, ToolError};
use swage_protocol::client::resource::{
    LackedResource, RefusedBecause, Resource, ResourceItem, ResourceRefusal, Standing,
};
use swage_protocol::hosting::{LoginFetchRequest, LoginFetchResponse, LoginPart};
use swage_storage::SecretRecord;
use swage_tool::context::ToolContext;
use swage_tool::run_access::{NEEDS, REFUSED, RunAccess, names_needs};
use swage_tool::tool::Tool;

use super::{Decision, NamedBy, NamingCall, TurnAccess, lacked};
use crate::login::{
    CALL_ENV, LoginServer, NoLogin, PROGRAM, add_to, name_asked_for, named, resource,
};
use crate::secret::{GLOBAL_SCOPE, SITE_SCOPE, is_login};
use crate::turn::Uuid;

/// What a turn keeps for its programs' logins until it ends.
#[derive(Default)]
pub(in crate::turn) struct TurnLogins {
    /// Started with the first command that could ask for one.
    server: Mutex<Option<Arc<LoginServer>>>,
    /// Whose programs ask: a delegated turn learns its session only once its
    /// first call is made.
    run: Mutex<Option<RunningIn>>,
    /// The fetches refused since a command's result last said so.
    refused: Mutex<Vec<LackedResource>>,
    /// What the person allowed once to each call now running, by the id the
    /// call's programs ask with.
    allowed_once: Mutex<HashMap<Uuid, Vec<Resource>>>,
}

/// The logins the person allowed once to one call. A program that has
/// [`Self::environment`] can fetch them until this is dropped, and none of the
/// turn's other programs can.
pub(crate) struct LoginsOfOneCall<'a> {
    access: &'a TurnAccess,
    /// The id the call's programs ask with, once a login was allowed.
    call: Option<Uuid>,
}

impl<'a> LoginsOfOneCall<'a> {
    pub(super) fn none(access: &'a TurnAccess) -> Self {
        Self { access, call: None }
    }

    pub(super) fn add(&mut self, login: Resource) {
        let call = *self.call.get_or_insert_with(Uuid::new_v4);
        lock(&self.access.logins.allowed_once)
            .entry(call)
            .or_default()
            .push(login);
    }

    /// What the call's programs show that they are its own with.
    pub(crate) fn environment(&self) -> Option<(String, String)> {
        self.call.map(|call| (CALL_ENV.into(), call.to_string()))
    }
}

impl Drop for LoginsOfOneCall<'_> {
    fn drop(&mut self) {
        if let Some(call) = self.call {
            lock(&self.access.logins.allowed_once).remove(&call);
        }
    }
}

/// The session and turn a program belongs to.
#[derive(Clone, Copy, Default)]
struct RunningIn {
    session_id: Option<Uuid>,
    turn_id: Option<Uuid>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// An error's own words, without the kind the gateway files it under.
fn in_words(error: GatewayError) -> String {
    match error {
        GatewayError::ValidationError(message) | GatewayError::RuntimeError(message) => message,
        other => other.to_string(),
    }
}

impl TurnAccess {
    /// Take note of whose call is about to run, before a program of it can
    /// ask for a login.
    pub(crate) fn running_in(&self, ctx: &dyn ToolContext) {
        *lock(&self.logins.run) = Some(RunningIn {
            session_id: ctx.session_id().parse().ok(),
            turn_id: ctx.turn_id(),
        });
    }

    fn login_server(self: &Arc<Self>) -> Result<Arc<LoginServer>, SandboxError> {
        let mut server = lock(&self.logins.server);
        if let Some(server) = &*server {
            return Ok(Arc::clone(server));
        }
        let started = Arc::new(LoginServer::start(Arc::downgrade(self))?);
        *server = Some(Arc::clone(&started));
        Ok(started)
    }

    /// Let commands run under `sandbox` fetch logins.
    pub(in crate::turn) fn open_logins_to(
        self: &Arc<Self>,
        sandbox: &mut swage_sandbox::SandboxConfig,
    ) -> Result<(), SandboxError> {
        self.login_server()?.configure(sandbox);
        Ok(())
    }

    /// What a command run with no sandbox is given to fetch logins with.
    pub(crate) fn login_environment(self: &Arc<Self>) -> Vec<(String, String)> {
        match self.login_server() {
            Ok(server) => server.environment(std::env::var("PATH").ok().as_deref()),
            Err(error) => {
                tracing::warn!(%error, "programs cannot fetch logins in this turn");
                Vec::new()
            }
        }
    }

    /// The logins that can be used now. A list that cannot be read opens
    /// none: a login is then found by no name.
    async fn stored_logins(&self) -> Vec<SecretRecord> {
        match self.state.secret_manager.usable_logins().await {
            Ok(logins) => logins,
            Err(error) => {
                tracing::warn!(%error, "the stored logins cannot be read, so this turn has none");
                Vec::new()
            }
        }
    }

    /// Add to `access` what the person decided about each login.
    pub(super) async fn add_logins(&self, access: &mut RunAccess) {
        add_to(
            access,
            &self.stored_logins().await,
            &self.agent_config.agent_id,
        );
    }

    /// The login a call names, under the name it is stored by.
    pub(super) async fn settle_login(&self, name: &str) -> Result<Resource, RefusedBecause> {
        match named(&self.stored_logins().await, name) {
            Ok(login) => Ok(resource(login)),
            Err(NoLogin::Unknown) => Err(RefusedBecause::NotFound),
            Err(NoLogin::Several | NoLogin::KeptFor(_)) => Err(RefusedBecause::NotOffered),
        }
    }

    /// The logins the turn may use or ask to, with how it stands with each. One
    /// kept for a plugin or a provider is nothing an agent can use.
    pub(crate) async fn offered_logins(&self) -> Vec<(SecretRecord, Standing)> {
        let access = self.now().await;
        self.stored_logins()
            .await
            .into_iter()
            .filter(|login| [GLOBAL_SCOPE, SITE_SCOPE].contains(&login.scope_kind.as_str()))
            .map(|login| {
                let standing = access.standing(&resource(&login));
                (login, standing)
            })
            .filter(|(_, standing)| *standing != Standing::CannotHave)
            .collect()
    }

    /// The names of the logins a program of the turn can fetch now.
    async fn open_logins(&self, access: &RunAccess) -> Vec<String> {
        let logins = self.stored_logins().await;
        logins
            .iter()
            .filter(|login| named(&logins, &login.name).is_ok())
            .map(resource)
            .filter(|login| matches!(access.standing(login), Standing::Has | Standing::CanTake))
            .map(|login| login.to_string())
            .collect()
    }

    /// Answer a program of the turn that asks for a login. The one rule says
    /// whether the turn may use it. Nobody is asked here, since a program
    /// cannot wait on a person as a call can: a login that waits for a yes is
    /// had by naming it with the call that runs the program.
    pub(crate) async fn fetch_login(&self, asked: &LoginFetchRequest) -> LoginFetchResponse {
        let run = lock(&self.logins.run).unwrap_or(RunningIn {
            session_id: self.session_id,
            turn_id: None,
        });
        match self.fetched(asked, run).await {
            Ok(value) => LoginFetchResponse::Given(value),
            Err(why) => LoginFetchResponse::Refused(why),
        }
    }

    async fn fetched(&self, asked: &LoginFetchRequest, run: RunningIn) -> Result<String, String> {
        let logins = self
            .state
            .secret_manager
            .usable_logins()
            .await
            .map_err(in_words)?;
        let name = name_asked_for(&logins, &asked.name);
        let login = match named(&logins, name) {
            Ok(login) => login,
            Err(none) => {
                let because = match none {
                    NoLogin::Unknown => RefusedBecause::NotFound,
                    NoLogin::Several | NoLogin::KeptFor(_) => RefusedBecause::NotOffered,
                };
                let named = Resource::here(ResourceItem::Login { name: name.into() });
                self.refuse_a_fetch(&named, Standing::CannotHave, Some(because), run)
                    .await?;
                return Err(format!("{}: {named}", none.says(name)));
            }
        };
        let wanted = resource(login);
        let mut access = self.now().await;
        if let Some(call) = asked.call
            && let Some(allowed) = lock(&self.logins.allowed_once).get(&call)
        {
            access.own.extend(allowed.iter().cloned());
        }
        let standing = access.standing(&wanted);
        match standing {
            Standing::Has => {}
            Standing::CanTake => {
                self.record_named(&wanted, standing, &Decision::Taken, run.asking())
                    .await?;
                let mut taken = self.taken();
                if !taken.contains(&wanted) {
                    taken.push(wanted.clone());
                }
            }
            Standing::MustAsk | Standing::CannotHave => {
                self.refuse_a_fetch(&wanted, standing, None, run).await?;
                let why = if standing == Standing::MustAsk {
                    "waits for the person's yes"
                } else {
                    "is not one this agent may use"
                };
                return Err(format!("the login \"{}\" {why}: {wanted}", login.name));
            }
        }
        let used = json!({
            "by": PROGRAM,
            "part": asked.part,
            "agent_id": self.agent_config.agent_id,
            "turn_id": run.turn_id,
        });
        let manager = &self.state.secret_manager;
        match asked.part {
            LoginPart::Value => manager
                .login_value(login.id, run.session_id, used)
                .await
                .map(|resolved| resolved.value)
                .map_err(in_words),
            LoginPart::Username => {
                let username = login.details.username.clone().ok_or_else(|| {
                    format!("no user name is kept with the login \"{}\"", login.name)
                })?;
                manager
                    .record_username_given(login, run.session_id, used)
                    .await
                    .map_err(in_words)?;
                Ok(username)
            }
        }
    }

    /// Refuse `call` where the turn cannot have the `login` it would enter in a
    /// page, before the person is asked about a use no answer would allow.
    pub(crate) async fn refuse_sign_in(
        &self,
        login: &SecretRecord,
        call: NamingCall<'_>,
    ) -> Result<(), ToolError> {
        let access = self.now().await;
        let wanted = resource(login);
        let standing = access.standing(&wanted);
        if !is_login(login) || standing != Standing::CannotHave {
            return Ok(());
        }
        self.record(&wanted, standing, &Decision::Refused(None), call)
            .await?;
        let lacks = vec![lacked(&wanted, standing, None)];
        Err(self.refused(call, lacks, &access).await)
    }

    /// Settle that `call` may enter `login` in a page. Which sites it may go
    /// to is settled before this, and `asked` says that the person was asked
    /// about this very use. One this turn has no word on is entered as the
    /// browser's own questions leave it. A yes is for this entry alone, unless
    /// the person had it remembered.
    pub(crate) async fn sign_in_with(
        &self,
        login: &SecretRecord,
        asked: bool,
        call: NamingCall<'_>,
    ) -> Result<(), ToolError> {
        if !is_login(login) {
            return Ok(());
        }
        let access = self.now().await;
        let wanted = resource(login);
        let standing = access.standing(&wanted);
        let decision = match standing {
            Standing::CannotHave => Decision::Refused(None),
            Standing::MustAsk if login.details.waits_for_yes && !asked => {
                self.ask(&wanted, call).await
            }
            _ => return Ok(()),
        };
        self.record(&wanted, standing, &decision, call).await?;
        if let Decision::Refused(because) = decision {
            let lacks = vec![lacked(&wanted, standing, because)];
            return Err(self.refused(call, lacks, &access).await);
        }
        Ok(())
    }

    /// Record a refused fetch and keep it for the result of the command whose
    /// program asked.
    async fn refuse_a_fetch(
        &self,
        login: &Resource,
        standing: Standing,
        because: Option<RefusedBecause>,
        run: RunningIn,
    ) -> Result<(), String> {
        self.record_named(login, standing, &Decision::Refused(because), run.asking())
            .await?;
        lock(&self.logins.refused).push(lacked(login, standing, because));
        Ok(())
    }

    /// Say in `result` which logins a program of the command that produced it
    /// asked for and was not given. The program names each login it was
    /// refused, which tells one command's from another's running beside it.
    pub(crate) async fn explain_logins(&self, tool: &dyn Tool, result: &mut Value) {
        // A Python program's own error can hold what a program it ran said.
        let output = ["output", "traceback"]
            .map(|field| result[field].as_str().unwrap_or_default())
            .join("\n");
        let mut lacks: Vec<LackedResource> = Vec::new();
        lock(&self.logins.refused).retain(|refused| {
            let said = output.contains(&refused.name);
            if said && !lacks.contains(refused) {
                lacks.push(refused.clone());
            }
            !said
        });
        if lacks.is_empty() {
            return;
        }
        let access = self.now().await;
        let mut refusal: ResourceRefusal =
            serde_json::from_value(result[REFUSED].clone()).unwrap_or_default();
        refusal.lacks.extend(lacks);
        self.name_open_logins(&mut refusal, &access).await;
        refusal.name_in = names_needs(tool).then(|| NEEDS.to_owned());
        if let (Some(result), Ok(refusal)) = (result.as_object_mut(), serde_json::to_value(refusal))
        {
            result.insert(REFUSED.into(), refusal);
        }
    }

    /// Say in `refusal` which logins are open instead, where it is a login
    /// the call lacked: what is open is named by the kinds that were lacked.
    pub(super) async fn name_open_logins(&self, refusal: &mut ResourceRefusal, access: &RunAccess) {
        let is_login = |lacked: &LackedResource| lacked.name.starts_with("login:");
        if !refusal.lacks.iter().any(is_login) {
            return;
        }
        if refusal.lacks.iter().all(is_login) {
            refusal.open.clear();
        }
        refusal.open.extend(self.open_logins(access).await);
    }
}

impl RunningIn {
    /// A program of the run, asking for a login.
    fn asking(self) -> NamedBy<'static> {
        NamedBy {
            session_id: self.session_id,
            turn_id: self.turn_id,
            asker: PROGRAM,
            call_id: None,
        }
    }
}
