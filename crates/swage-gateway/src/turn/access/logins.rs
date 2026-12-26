//! The logins among what a turn may use, and a program of the turn fetching
//! one (`crate::login`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use swage_core::secret_masking::HeldSecretValue;
use swage_core::{GatewayError, SandboxError, ToolError};
use swage_protocol::client::question::QuestionSubject;
use swage_protocol::client::resource::{
    LackedResource, RefusedBecause, Resource, ResourceItem, ResourceRefusal, Standing,
};
use swage_protocol::hosting::{LoginFetchRequest, LoginPart};
use swage_storage::SecretRecord;
use swage_tool::context::ToolContext;
use swage_tool::run_access::{NEEDS, REFUSED, RunAccess, names_needs};
use swage_tool::tool::Tool;

use super::{Decision, NamedBy, NamingCall, Taken, TurnAccess, lacked};
use crate::login::{CALL_ENV, LoginServer, PROGRAM, add_to, name_asked_for, named, resource};
use crate::secret::{GLOBAL_SCOPE, SITE_SCOPE, SecretManager, is_login};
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
    allowed_once: Mutex<HashMap<Uuid, Vec<Taken>>>,
    /// The one-time codes the turn was given, masked for as long as something
    /// of it can print one.
    codes: Mutex<Vec<HeldSecretValue>>,
}

/// One reading of the logins that can be used, or why they could not be read.
pub(super) struct StoredLogins(Result<Vec<SecretRecord>, String>);

impl StoredLogins {
    fn list(&self) -> &[SecretRecord] {
        self.0.as_deref().unwrap_or_default()
    }

    /// The login `resource` names, by its id.
    fn record(&self, resource: &Resource) -> Option<&SecretRecord> {
        let ResourceItem::Login { id: Some(id), .. } = &resource.item else {
            return None;
        };
        self.list().iter().find(|login| login.id == *id)
    }

    pub(super) fn times_marked(&self, resource: &Resource) -> Option<u32> {
        self.record(resource).map(|login| login.times_marked)
    }

    /// The login a call names, as the one stored under that name.
    pub(super) fn settle(&self, name: &str) -> Result<Resource, RefusedBecause> {
        match named(self.list(), name) {
            Ok(login) => Ok(resource(login)),
            Err(none) => Err(none.because()),
        }
    }
}

/// A fetch the turn may have, to be read with no hold on the turn: reading a
/// login from the person's password store can take a minute, and the turn's
/// way to its logins closes as soon as the turn is over.
pub(crate) struct AdmittedFetch {
    login: SecretRecord,
    part: LoginPart,
    session_id: Option<Uuid>,
    used: Value,
    secrets: Arc<SecretManager>,
}

impl AdmittedFetch {
    pub(crate) fn login(&self) -> &SecretRecord {
        &self.login
    }

    pub(crate) async fn read(&self) -> Result<String, String> {
        let (login, used) = (&self.login, self.used.clone());
        match self.part {
            LoginPart::Value => self
                .secrets
                .login_value(login.id, self.session_id, used)
                .await
                .map(|resolved| resolved.value)
                .map_err(in_words),
            LoginPart::Username => {
                let username = login.details.username.clone().ok_or_else(|| {
                    format!("no user name is kept with the login \"{}\"", login.name)
                })?;
                self.secrets
                    .record_username_given(login, self.session_id, used)
                    .await
                    .map_err(in_words)?;
                Ok(username)
            }
        }
    }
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

    pub(super) fn add(&mut self, login: Taken) {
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

/// The logins among `had` that no mark has ended the hold on since.
fn still_had(had: &[Taken], logins: &StoredLogins) -> Vec<Resource> {
    had.iter()
        .filter(|had| {
            had.times_marked.is_some() && had.times_marked == logins.times_marked(&had.resource)
        })
        .map(|had| had.resource.clone())
        .collect()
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

    /// The logins that can be used now.
    pub(super) async fn stored_logins(&self) -> StoredLogins {
        let logins = self.state.secret_manager.usable_logins().await;
        if let Err(error) = &logins {
            tracing::warn!(%error, "the stored logins cannot be read, so this turn has none");
        }
        StoredLogins(logins.map_err(in_words))
    }

    /// How often the login `resource` names has been marked by now.
    pub(super) async fn marked_now(&self, resource: &Resource) -> Option<u32> {
        self.stored_logins().await.times_marked(resource)
    }

    /// Add to `access` what the person decided about each of `logins`, and
    /// those the turn has that no mark has ended its hold on. Where the list
    /// could not be read nobody knows what they decided, so none is had.
    pub(super) fn add_logins(&self, access: &mut RunAccess, logins: &StoredLogins) {
        access.logins_unread = logins.0.is_err();
        add_to(access, logins.list(), &self.agent_config.agent_id);
        access.own.extend(still_had(&self.taken(), logins));
    }

    /// The logins the turn may use or ask to, with how it stands with each, or
    /// why they could not be read. One kept for a plugin or a provider is
    /// nothing an agent can use.
    pub(crate) async fn offered_logins(&self) -> Result<Vec<(SecretRecord, Standing)>, String> {
        let (access, logins) = self.now_with_logins().await;
        Ok(logins
            .0?
            .into_iter()
            .filter(|login| [GLOBAL_SCOPE, SITE_SCOPE].contains(&login.scope_kind.as_str()))
            .map(|login| {
                let standing = access.standing(&resource(&login));
                (login, standing)
            })
            .filter(|(_, standing)| *standing != Standing::CannotHave)
            .collect())
    }

    /// The names of the logins a program of the turn can fetch now.
    async fn open_logins(&self) -> Vec<String> {
        let (access, logins) = self.now_with_logins().await;
        let logins = logins.list();
        logins
            .iter()
            .filter(|login| named(logins, &login.name).is_ok())
            .map(resource)
            .filter(|login| matches!(access.standing(login), Standing::Has | Standing::CanTake))
            .map(|login| login.to_string())
            .collect()
    }

    /// Settle whether a program of the turn is given the login it asks for. The
    /// one rule says whether the turn may use it. Nobody is asked here, since a
    /// program cannot wait on a person as a call can: a login that waits for a
    /// yes is had by naming it with the call that runs the program.
    pub(crate) async fn admit_fetch(
        &self,
        asked: &LoginFetchRequest,
    ) -> Result<AdmittedFetch, String> {
        let run = lock(&self.logins.run).unwrap_or(RunningIn {
            session_id: self.session_id,
            turn_id: None,
        });
        let (mut access, stored) = self.now_with_logins().await;
        let logins = stored.0.as_deref().map_err(Clone::clone)?;
        let name = name_asked_for(logins, &asked.name);
        let login = match named(logins, name) {
            Ok(login) => login,
            Err(none) => {
                let named = Resource::here(ResourceItem::Login {
                    name: name.into(),
                    id: None,
                });
                self.refuse_a_fetch(&named, Standing::CannotHave, Some(none.because()), run)
                    .await?;
                return Err(format!("{}: {named}", none.says(name)));
            }
        };
        let wanted = resource(login);
        if let Some(call) = asked.call
            && let Some(allowed) = lock(&self.logins.allowed_once).get(&call)
        {
            access.own.extend(still_had(allowed, &stored));
        }
        let standing = access.standing(&wanted);
        match standing {
            Standing::Has => {}
            Standing::CanTake => {
                self.record_named(&wanted, standing, &Decision::Taken, run.asking())
                    .await?;
                self.take(Taken {
                    resource: wanted,
                    times_marked: Some(login.times_marked),
                });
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
        Ok(AdmittedFetch {
            login: login.clone(),
            part: asked.part,
            session_id: run.session_id,
            used,
            secrets: Arc::clone(&self.state.secret_manager),
        })
    }

    /// Keep a value the turn is about to be given masked while the turn goes
    /// on, where it is a one-time code. Any other stays masked in any case.
    pub(crate) fn keep_masked(&self, login: &SecretRecord, value: &str) {
        if crate::secret::gives_one_time_codes(login) {
            let masked = self.state.storage.registered_secret_values();
            lock(&self.logins.codes).push(masked.hold(value));
        }
    }

    /// Refuse `call` where the turn cannot have the `login` it would enter in a
    /// page, before the person is asked about a use no answer would allow.
    pub(crate) async fn refuse_sign_in(
        &self,
        login: &SecretRecord,
        call: NamingCall<'_>,
    ) -> Result<(), ToolError> {
        if !is_login(login) {
            return Ok(());
        }
        let (access, _) = self.now_with_logins().await;
        let wanted = resource(login);
        let standing = access.standing(&wanted);
        if standing != Standing::CannotHave {
            return Ok(());
        }
        self.record(&wanted, standing, &Decision::Refused(None), call)
            .await?;
        let lacks = vec![lacked(&wanted, standing, None)];
        Err(self.refused(call, lacks, &access).await)
    }

    /// Settle that `call` may enter `login` in a page, which is the `entry`
    /// the browser's own questions ask about. Which sites it may go to is
    /// settled before this. One this turn has no word on is entered as those
    /// questions leave it. One the person marked waits for their yes to this
    /// very entry, given for this call or remembered: a call can pass its
    /// review in a turn that nobody attends, or by an answer that was
    /// forgotten since the turn began.
    pub(crate) async fn sign_in_with(
        &self,
        login: &SecretRecord,
        entry: &QuestionSubject,
        call: NamingCall<'_>,
    ) -> Result<(), ToolError> {
        if !is_login(login) {
            return Ok(());
        }
        let (access, logins) = self.now_with_logins().await;
        let wanted = resource(login);
        // What the call was settled by may have changed since it was read.
        let marked = match logins.record(&wanted) {
            Some(login) => login.details.waits_for_yes,
            None => login.details.waits_for_yes || access.logins_unread,
        };
        let standing = access.standing(&wanted);
        let decision = match standing {
            Standing::CannotHave => Decision::Refused(None),
            Standing::MustAsk if marked && !self.allowed_entry(entry, call).await => {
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

    /// Whether the person said yes to `entry`, for `call` or for longer.
    async fn allowed_entry(&self, entry: &QuestionSubject, call: NamingCall<'_>) -> bool {
        let for_this_call = call
            .ctx
            .call_admission()
            .and_then(|admission| admission.allowed());
        if for_this_call.is_some_and(|allowed| allowed.covers(entry)) {
            return true;
        }
        let session_id = call.ctx.session_id().parse().ok().or(self.session_id);
        crate::question::SessionAnswers::load(&self.state, session_id, self.topic_id)
            .await
            .subjects()
            .iter()
            .any(|allowed| allowed.covers(entry))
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
        let mut refusal: ResourceRefusal =
            serde_json::from_value(result[REFUSED].clone()).unwrap_or_default();
        refusal.lacks.extend(lacks);
        self.name_open_logins(&mut refusal).await;
        refusal.name_in = names_needs(tool).then(|| NEEDS.to_owned());
        if let (Some(result), Ok(refusal)) = (result.as_object_mut(), serde_json::to_value(refusal))
        {
            result.insert(REFUSED.into(), refusal);
        }
    }

    /// Say in `refusal` which logins are open instead, where it is a login
    /// the call lacked: what is open is named by the kinds that were lacked.
    pub(super) async fn name_open_logins(&self, refusal: &mut ResourceRefusal) {
        let is_login = |lacked: &LackedResource| lacked.name.starts_with("login:");
        if !refusal.lacks.iter().any(is_login) {
            return;
        }
        if refusal.lacks.iter().all(is_login) {
            refusal.open.clear();
        }
        refusal.open.extend(self.open_logins().await);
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
