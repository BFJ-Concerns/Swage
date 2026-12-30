//! The logins among what a turn may use, and a program of the turn fetching
//! one (`crate::login`).

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use swage_core::secret_masking::HeldSecretValue;
use swage_core::{GatewayError, SandboxError, ToolError};
use swage_protocol::client::question::{QuestionOwner, QuestionSubject};
use swage_protocol::client::resource::{
    LackedResource, RefusedBecause, Resource, ResourceItem, ResourceRefusal, Standing,
};
use swage_protocol::hosting::{LoginFetchRequest, LoginPart};
use swage_storage::{DecidedFor, Decision, SecretRecord};
use swage_tool::context::ToolContext;
use swage_tool::run_access::{
    ABOUT_REFUSED, NEEDS, REFUSED, RunAccess, about_refused, names_needs,
};
use swage_tool::tool::Tool;
use tokio_util::sync::CancellationToken;

use super::{NamingCall, RecordedCall, Taken, TurnAccess, lacked};
use crate::login::{
    CALL_ENV, LoginServer, PROGRAM, add_to, hold_to, name_asked_for, named, resource,
};
use crate::secret::{GLOBAL_SCOPE, Given, SITE_SCOPE, SecretManager, is_login};
use crate::turn::Uuid;

/// What a turn keeps for its programs' logins until it ends.
#[derive(Default)]
pub(in crate::turn) struct TurnLogins {
    /// Started with the first command that could ask for one.
    server: Mutex<Option<Arc<LoginServer>>>,
    /// Whose programs ask: a delegated turn learns its session only once its
    /// first call is made.
    run: Mutex<Option<RunningIn>>,
    /// The fetches refused that no command's result has told of yet.
    refused: Mutex<Vec<RefusedFetch>>,
    /// Each call now running, by the id its programs ask with, with what the
    /// person allowed it once.
    allowed_once: Mutex<HashMap<Uuid, (Vec<Taken>, CancellationToken)>>,
    /// The one-time codes the turn was given, masked for as long as something
    /// of it can print one.
    codes: Mutex<Vec<HeldSecretValue>>,
}

struct RefusedFetch {
    /// The call whose program asked. A Python program outlives the calls that
    /// run in it, and names none.
    call: Option<Uuid>,
    lacked: LackedResource,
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

    /// How often each has been marked, by its id.
    pub(super) fn marks(&self) -> BTreeMap<Uuid, u32> {
        self.list()
            .iter()
            .map(|login| (login.id, login.times_marked))
            .collect()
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
    run: RunningIn,
    /// A read that depends on a one-command grant ends with the command.
    call_ended: Option<CancellationToken>,
    used: Value,
    secrets: Arc<SecretManager>,
}

impl AdmittedFetch {
    fn command_ended(&self) -> String {
        format!("the command allowed {} has ended", resource(&self.login))
    }

    pub(crate) async fn read(&self) -> Result<Fetched, String> {
        let Some(ended) = &self.call_ended else {
            return self.read_part().await;
        };
        tokio::select! {
            biased;
            _ = ended.cancelled() => Err(self.command_ended()),
            value = self.read_part() => value,
        }
    }

    async fn read_part(&self) -> Result<Fetched, String> {
        let login = &self.login;
        match self.part {
            LoginPart::Value => self
                .secrets
                .login_value(login.id, self.run.session_id)
                .await
                .map(|resolved| Fetched {
                    value: resolved.value,
                    observed_at: resolved.observed_at,
                })
                .map_err(in_words),
            LoginPart::Username => login
                .details
                .username
                .clone()
                .map(|value| Fetched {
                    value,
                    observed_at: None,
                })
                .ok_or_else(|| format!("no user name is kept with the login \"{}\"", login.name)),
        }
    }

    /// Record that the program is given what was read, once nothing is left
    /// that could refuse it.
    async fn record_given(&self, fetched: &Fetched) -> Result<(), String> {
        let mut used = self.used.clone();
        let what = match self.part {
            LoginPart::Value => {
                used["observed_at"] = json!(fetched.observed_at);
                Given::Value
            }
            LoginPart::Username => Given::Username,
        };
        self.secrets
            .record_given(&self.login, self.run.session_id, what, used)
            .await
            .map_err(in_words)
    }
}

/// What a fetch read, before anything is given it.
pub(crate) struct Fetched {
    value: String,
    observed_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// The logins of one call while it runs: those the person allowed it once,
/// which a program that has [`Self::environment`] can fetch until this is
/// dropped and none of the turn's other programs can, and those its programs
/// were refused.
pub(crate) struct LoginsOfOneCall<'a> {
    access: &'a TurnAccess,
    /// The id the call's programs ask with.
    call: Uuid,
}

impl<'a> LoginsOfOneCall<'a> {
    pub(super) fn begin(access: &'a TurnAccess) -> Self {
        let call = Uuid::new_v4();
        lock(&access.logins.allowed_once).insert(call, Default::default());
        Self { access, call }
    }

    pub(super) fn add(&mut self, login: Taken) {
        let mut grants = lock(&self.access.logins.allowed_once);
        let (allowed, _) = grants.entry(self.call).or_default();
        allowed.push(login);
    }

    pub(crate) fn id(&self) -> Uuid {
        self.call
    }

    /// What the call's programs show that they are its own with.
    pub(crate) fn environment(&self) -> (String, String) {
        (CALL_ENV.into(), self.call.to_string())
    }
}

impl Drop for LoginsOfOneCall<'_> {
    fn drop(&mut self) {
        if let Some((_, ended)) = lock(&self.access.logins.allowed_once).remove(&self.call) {
            ended.cancel();
        }
    }
}

/// The session and turn a program belongs to.
#[derive(Clone, Copy, Default)]
struct RunningIn {
    session_id: Option<Uuid>,
    turn_id: Option<Uuid>,
    /// Whose record a decision about its programs belongs to.
    owner: Option<DecidedFor>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Whether the date `login` is kept until has come. Asked at the last step
/// before a value is handed over: the date can pass while the rest of the
/// turn's permissions are loaded after the list of unexpired logins.
fn past_its_date(login: &SecretRecord) -> bool {
    matches!(
        &login.details.kept_until,
        Some(swage_storage::KeptUntil::Date { at }) if *at <= chrono::Utc::now()
    )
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

/// Whether `output` names the login `name`, and not one whose name goes on from
/// it.
fn names(output: &str, name: &str) -> bool {
    output.match_indices(name).any(|(at, _)| {
        let mut after = output[at + name.len()..].chars();
        match after.next() {
            Some('-' | '_') => false,
            Some('.' | '@') => !after.next().is_some_and(char::is_alphanumeric),
            Some(next) => !next.is_alphanumeric(),
            None => true,
        }
    })
}

/// An error's own words, without the kind the gateway files it under.
fn in_words(error: GatewayError) -> String {
    match error {
        GatewayError::ValidationError(message) | GatewayError::RuntimeError(message) => message,
        other => other.to_string(),
    }
}

impl TurnAccess {
    /// Take note of whose call is about to run, before anything it needs is
    /// settled and before a program of it can ask for a login. A delegated
    /// turn learns here which conversation it is in, and its commands reach
    /// from then on what the person's remembered answers there opened.
    pub(crate) fn running_in(&self, ctx: &dyn ToolContext) {
        let known = self.answer_session();
        *lock(&self.logins.run) = Some(RunningIn {
            session_id: ctx.session_id().parse().ok(),
            turn_id: ctx.turn_id(),
            owner: Some(RecordedCall::new(PROGRAM, ctx).owner),
        });
        if known.is_none() && self.answer_session().is_some() {
            self.state.sandbox_grants.changed();
        }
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
    pub(super) fn add_logins(
        &self,
        access: &mut RunAccess,
        logins: &StoredLogins,
        taken: &[Taken],
    ) {
        access.logins_unread = logins.0.is_err();
        add_to(access, logins.list(), &self.agent_config.agent_id);
        access.own.extend(still_had(taken, logins));
        if let Some(handed_on) = &mut access.handed_on {
            hold_to(handed_on, logins.list());
        }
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
            ..RunningIn::default()
        });
        let (login, call_ended) = self.check_fetch(asked, run, None).await?;
        let used = json!({
            "by": PROGRAM,
            "part": asked.part,
            "agent_id": self.agent_config.agent_id,
            "turn_id": run.turn_id,
        });
        Ok(AdmittedFetch {
            login,
            part: asked.part,
            run,
            call_ended,
            used,
            secrets: Arc::clone(&self.state.secret_manager),
        })
    }

    /// Reading a password store can outlast a grant, a login or its value.
    /// Check the same request against the current record before giving it out.
    pub(crate) async fn finish_fetch(
        &self,
        asked: &LoginFetchRequest,
        fetch: &AdmittedFetch,
        fetched: Fetched,
    ) -> Result<String, String> {
        self.check_fetch(asked, fetch.run, Some(&fetch.login))
            .await?;
        if fetch
            .call_ended
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Err(fetch.command_ended());
        }
        if past_its_date(&fetch.login) {
            let wanted = resource(&fetch.login);
            self.refuse_a_fetch(
                &wanted,
                Standing::CannotHave,
                Some(RefusedBecause::NotFound),
                fetch.run,
                asked.call,
            )
            .await?;
            return Err(format!(
                "the login expired while it was being read: {wanted}"
            ));
        }
        fetch.record_given(&fetched).await?;
        self.keep_masked(&fetch.login, &fetched.value);
        Ok(fetched.value)
    }

    async fn check_fetch(
        &self,
        asked: &LoginFetchRequest,
        run: RunningIn,
        read: Option<&SecretRecord>,
    ) -> Result<(SecretRecord, Option<CancellationToken>), String> {
        let (mut access, stored) = self.now_with_logins().await;
        let logins = stored.0.as_deref().map_err(Clone::clone)?;
        let name = name_asked_for(&asked.name);
        let login = match named(logins, name) {
            Ok(login) => login,
            Err(none) => {
                let named = Resource::here(ResourceItem::Login {
                    name: name.into(),
                    id: None,
                });
                self.refuse_a_fetch(
                    &named,
                    Standing::CannotHave,
                    Some(none.because()),
                    run,
                    asked.call,
                )
                .await?;
                return Err(format!("{}: {named}", none.says(name)));
            }
        };
        let wanted = resource(login);
        let mut call_ended = None;
        if let Some(call) = asked.call
            && let Some((allowed, ended)) = lock(&self.logins.allowed_once).get(&call)
            && still_had(allowed, &stored)
                .iter()
                .any(|had| had.covers(&wanted))
        {
            access.own.push(wanted.clone());
            call_ended = Some(ended.clone());
        }
        let standing = access.standing(&wanted);
        if matches!(standing, Standing::Has | Standing::CanTake)
            && let Some(read) = read
            && (read.id != login.id || read.updated_at != login.updated_at)
        {
            self.refuse_a_fetch(
                &resource(read),
                Standing::CannotHave,
                Some(RefusedBecause::NotOffered),
                run,
                asked.call,
            )
            .await?;
            return Err(format!(
                "the login changed while it was being read: {wanted}"
            ));
        }
        match standing {
            // A login allowed to this call or taken is on the record already.
            Standing::Has => self
                .note_had(&access, &wanted, &run.asking())
                .await
                .map_err(|error| error.to_string())?,
            Standing::CanTake => {
                self.write_record(Some(&wanted), standing, &Decision::Taken, &run.asking())
                    .await?;
                self.take(Taken::new(
                    wanted,
                    &Decision::Taken,
                    Some(login.times_marked),
                ))
                .await;
            }
            Standing::MustAsk | Standing::CannotHave => {
                self.refuse_a_fetch(&wanted, standing, None, run, asked.call)
                    .await?;
                let why = if standing == Standing::MustAsk {
                    "waits for the person's yes"
                } else {
                    "is not one this agent may use"
                };
                return Err(format!("the login \"{}\" {why}: {wanted}", login.name));
            }
        }
        Ok((login.clone(), call_ended))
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
        self.record(
            &wanted,
            standing,
            &Decision::Refused(None),
            &call.recorded(),
        )
        .await?;
        let lacks = vec![lacked(&wanted, standing, None)];
        Err(self.refused(call, lacks, &access).await)
    }

    /// A browser review and a login that needs permission ask about the
    /// same entry. A yes here never opens the login to a program.
    pub(crate) async fn sign_in_with(
        &self,
        login: &SecretRecord,
        entry: &QuestionSubject,
        prompt: String,
        call: NamingCall<'_>,
    ) -> Result<Option<u32>, ToolError> {
        let (access, logins) = self.now_with_logins().await;
        let wanted = resource(login);
        let standing = access.standing(&wanted);
        let reviewed = call
            .ctx
            .call_admission()
            .and_then(|admission| admission.allowed_login())
            .filter(|(allowed, _)| allowed.covers(entry));
        let (decision, marks) = match (standing, reviewed) {
            (Standing::CannotHave, _) => (Decision::Refused(None), None),
            (_, Some((_, marks))) => {
                if Some(marks) == logins.times_marked(&wanted) {
                    return Ok(Some(marks));
                }
                (Decision::Refused(None), None)
            }
            (Standing::MustAsk, None) if !self.remembered_entry(entry, call).await => {
                self.record(&wanted, standing, &Decision::Asked, &call.recorded())
                    .await?;
                self.ask(entry.clone(), prompt, call).await
            }
            _ => return Ok(None),
        };
        self.record(&wanted, standing, &decision, &call.recorded())
            .await?;
        if let Decision::Refused(because) = decision {
            let lacks = vec![lacked(&wanted, standing, because)];
            return Err(self.refused(call, lacks, &access).await);
        }
        let marks = marks.unwrap_or(login.times_marked);
        if self.marked_now(&wanted).await != Some(marks) {
            let lacks = vec![lacked(&wanted, standing, None)];
            return Err(self.refused(call, lacks, &access).await);
        }
        Ok(Some(marks))
    }

    /// An unlock can outlast a grant. Recheck without asking another
    /// question or admitting the value under a later mark.
    pub(crate) async fn finish_sign_in(
        &self,
        read: &SecretRecord,
        entry: &QuestionSubject,
        allowed: Option<u32>,
        call: NamingCall<'_>,
    ) -> Result<(), ToolError> {
        let wanted = resource(read);
        let (access, logins) = self.now_with_logins().await;
        let standing = access.standing(&wanted);
        let remembered = standing == Standing::MustAsk
            && allowed.is_none()
            && self.remembered_entry(entry, call).await;
        let login = logins.record(&wanted).filter(|login| !past_its_date(login));
        let current = login.is_some_and(|login| {
            login.updated_at == read.updated_at
                && login.times_marked == allowed.unwrap_or(read.times_marked)
        });
        if current
            && standing != Standing::CannotHave
            && (standing != Standing::MustAsk || allowed.is_some() || remembered)
        {
            return Ok(());
        }
        // One marked since can still be had, by asking again.
        let standing = match login {
            Some(_) if current || standing == Standing::MustAsk => standing,
            _ => Standing::CannotHave,
        };
        self.record(
            &wanted,
            standing,
            &Decision::Refused(None),
            &call.recorded(),
        )
        .await?;
        let lacks = vec![lacked(&wanted, standing, None)];
        Err(self.refused(call, lacks, &access).await)
    }

    /// Use the helper's session as soon as its tools are bound. A command
    /// without a bound turn can still supply a session for its calls.
    pub(super) fn answer_session(&self) -> Option<Uuid> {
        self.session_id
            .or_else(|| self.delegated_session.get().map(|child| child.session_id))
            .or_else(|| lock(&self.logins.run).as_ref()?.session_id)
    }

    /// Where the turn's work is asked about, with the session it has turned
    /// out to run in where it was handed on before it had one.
    pub(crate) fn answer_place(
        &self,
        session_id: Option<Uuid>,
    ) -> Option<swage_protocol::client::question::QuestionPlace> {
        let mut place = self.place.clone()?;
        if let (true, Some(session_id)) = (place.session_id.is_nil(), session_id) {
            place.session_id = session_id;
        }
        Some(place)
    }

    async fn remembered_entry(&self, entry: &QuestionSubject, call: NamingCall<'_>) -> bool {
        let session_id = call.ctx.session_id().parse().ok().or(self.session_id);
        crate::question::SessionAnswers::load_for(
            &self.state,
            session_id,
            self.answer_place(session_id).as_ref(),
        )
        .await
        .within(self.handed_on())
        .cover(entry)
    }

    /// Record a refused fetch and keep it for the result of the command whose
    /// program asked.
    async fn refuse_a_fetch(
        &self,
        login: &Resource,
        standing: Standing,
        because: Option<RefusedBecause>,
        run: RunningIn,
        call: Option<Uuid>,
    ) -> Result<(), String> {
        let refused = Decision::Refused(because);
        self.write_record(Some(login), standing, &refused, &run.asking())
            .await?;
        lock(&self.logins.refused).push(RefusedFetch {
            call,
            lacked: lacked(login, standing, because),
        });
        Ok(())
    }

    /// Say in `result` which logins a program of `call`, which produced it,
    /// asked for and was not given. One refused to a program that names no
    /// call, or whose call ended before it asked, is told where the output
    /// names that login: the program that asks says which it was refused.
    pub(crate) async fn explain_logins(&self, call: Uuid, tool: &dyn Tool, result: &mut Value) {
        // A Python program's own error can hold what a program it ran said.
        let output = ["output", "traceback"]
            .map(|field| result[field].as_str().unwrap_or_default())
            .join("\n");
        let mut lacks: Vec<LackedResource> = Vec::new();
        let running: Vec<Uuid> = lock(&self.logins.allowed_once).keys().copied().collect();
        lock(&self.logins.refused).retain(|refused| {
            let told = refused.call == Some(call)
                || (!refused.call.is_some_and(|other| running.contains(&other))
                    && names(&output, &refused.lacked.name));
            if told && !lacks.contains(&refused.lacked) {
                lacks.push(refused.lacked.clone());
            }
            !told
        });
        if lacks.is_empty() {
            return;
        }
        let mut refusal: ResourceRefusal =
            serde_json::from_value(result[REFUSED].clone()).unwrap_or_default();
        refusal.lacks.extend(lacks);
        self.name_open_logins(&mut refusal).await;
        refusal.name_in = names_needs(tool).then(|| NEEDS.to_owned());
        if let Some(result) = result.as_object_mut() {
            result.insert(ABOUT_REFUSED.into(), about_refused(&refusal, true).into());
            result.insert(REFUSED.into(), json!(refusal));
        }
    }

    /// Say in `refusal` which logins are open instead, where it is a login
    /// the call lacked: what is open is named by the kinds that were lacked.
    pub(super) async fn name_open_logins(&self, refusal: &mut ResourceRefusal) {
        let is_login = |lacked: &LackedResource| lacked.name.starts_with("login:");
        if !refusal.lacks.iter().any(is_login) {
            return;
        }
        let folders_too = refusal.lacks.iter().any(|lacked| !is_login(lacked));
        refusal
            .open
            .retain(|open| folders_too && !open.starts_with("login:"));
        refusal.open.extend(self.open_logins().await);
    }
}

impl RunningIn {
    /// A program of the run, asking for a login.
    fn asking(self) -> RecordedCall {
        let session_id = self.session_id.unwrap_or_default();
        let of_the_turn = self.turn_id.map(QuestionOwner::Turn);
        RecordedCall {
            tool: PROGRAM.to_owned(),
            session_id: session_id.to_string(),
            owner: self.owner.unwrap_or_else(|| {
                of_the_turn
                    .unwrap_or(QuestionOwner::Session(session_id))
                    .into()
            }),
            call_id: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{HANG_BOUND, sqlite_state_with_session};
    use swage_protocol::client::permission::PermissionPreset;
    use swage_protocol::hosting::{KeptUntil, LoginDetails, LoginFetchResponse};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{UnixListener, UnixStream};
    use tokio::time::timeout;

    /// A real password command waits for the test to unlock it over a
    /// socket. EOF on that socket also tells us when the command has gone.
    async fn turn_with_login(
        store: &std::path::Path,
        waits_for_yes: bool,
    ) -> (Arc<TurnAccess>, SecretRecord) {
        let (state, session_id) = sqlite_state_with_session().await;
        let login = state
            .secret_manager
            .store_secret(swage_storage::NewSecretRecord {
                id: Uuid::new_v4(),
                name: "mail".into(),
                material_kind: "password".into(),
                owner_kind: "operator".into(),
                backend_kind: crate::secret::COMMAND_BACKEND.into(),
                scope_kind: GLOBAL_SCOPE.into(),
                scope_id: None,
                external_reference: Some(format!(
                    "exec python3 -c 'import socket, sys; s = socket.socket(socket.AF_UNIX); \
                     s.connect(sys.argv[1]); print(s.recv(128).decode())' '{}'",
                    store.display()
                )),
                metadata: json!({}),
                value: None,
                details: LoginDetails {
                    waits_for_yes,
                    kept_until: Some(KeptUntil::Date {
                        at: chrono::Utc::now() + chrono::Duration::hours(1),
                    }),
                    ..Default::default()
                },
            })
            .await
            .unwrap();
        let turn = TurnAccess {
            place: None,
            delegated_session: Default::default(),
            state,
            config: swage_config::ResolvedConfig {
                permission_preset: PermissionPreset::TakesWhatItNeeds,
                ..Default::default()
            },
            agent_config: crate::turn::AgentConfig::new("gateway"),
            session_metadata: None,
            topic_id: None,
            active_workspace_attachment_id: None,
            session_id: Some(session_id),
            handed_on: None,
            taken: Default::default(),
            logins: Default::default(),
        };
        (Arc::new(turn), login)
    }

    async fn waiting(
        turn: &Arc<TurnAccess>,
        listener: &UnixListener,
        call: Option<Uuid>,
    ) -> (UnixStream, UnixStream) {
        let (_, socket) = turn
            .login_environment()
            .into_iter()
            .find(|(key, _)| key == crate::login::SOCKET_ENV)
            .unwrap();
        let mut program = UnixStream::connect(socket).await.unwrap();
        let request = LoginFetchRequest {
            name: "login:mail".into(),
            part: LoginPart::Value,
            call,
        };
        let mut line = serde_json::to_vec(&request).unwrap();
        line.push(b'\n');
        program.write_all(&line).await.unwrap();
        let (store, _) = timeout(HANG_BOUND, listener.accept())
            .await
            .unwrap()
            .unwrap();
        (program, store)
    }

    async fn refused(mut program: UnixStream) -> String {
        let mut reply = Vec::new();
        timeout(HANG_BOUND, program.read_to_end(&mut reply))
            .await
            .unwrap()
            .unwrap();
        match serde_json::from_slice(&reply).unwrap() {
            LoginFetchResponse::Refused(why) => why,
            LoginFetchResponse::Given(_) => panic!("the program received the login"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_login_is_checked_again_when_the_password_store_unlocks() {
        for change in ["revoke", "mark", "expire", "withdraw"] {
            let (store, listener) = swage_sandbox::SocketManager::create("store").unwrap();
            let (turn, login) = turn_with_login(store.path(), false).await;
            let (program, mut unlock) = waiting(&turn, &listener, None).await;
            if change == "expire" {
                // Advance the store's clock without editing the login.
                let later = chrono::Utc::now() + chrono::Duration::hours(2);
                let ended = turn.state.storage.ended_secrets(later).await.unwrap();
                assert_eq!(ended[0].id, login.id);
            } else if change == "revoke" {
                turn.state
                    .secret_manager
                    .revoke_secret(login.id)
                    .await
                    .unwrap();
            } else {
                let mut details = login.details;
                match change {
                    "mark" => details.waits_for_yes = true,
                    "withdraw" => details.agents = Some(Vec::new()),
                    _ => unreachable!(),
                }
                turn.state
                    .storage
                    .set_secret_details(
                        login.id,
                        login.name,
                        details,
                        swage_storage::model::SecretChangeMaker {
                            source: "settings",
                            session_id: None,
                            by_agent: false,
                        },
                    )
                    .await
                    .unwrap();
            }
            unlock.write_all(b"mail-password").await.unwrap();
            let why = refused(program).await;
            assert!(why.contains("login:mail"), "{change}: {why}");
            if change == "mark" {
                assert!(why.contains("waits for the person's yes"), "{why}");
            }
            let events = turn.state.storage.list_audit_events().await.unwrap();
            assert!(
                !events.iter().any(|event| event.event_kind == "accessed"),
                "{change}: the record says a program was given what it was refused"
            );
            let kept = turn.state.storage.get_secret(login.id).await.unwrap();
            assert_eq!(kept.unwrap().last_used_at, None, "{change}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_password_store_read_ends_with_the_program_or_its_one_command_grant() {
        for once in [false, true] {
            let (store, listener) = swage_sandbox::SocketManager::create("store").unwrap();
            let (turn, login) = turn_with_login(store.path(), once).await;
            let mut grant = LoginsOfOneCall::begin(&turn);
            if once {
                grant.add(Taken::new(
                    resource(&login),
                    &Decision::Allowed(swage_protocol::client::question::AnswerScope::Once),
                    Some(login.times_marked),
                ));
            }
            let call = Some(grant.id());
            let (program, mut unlock) = waiting(&turn, &listener, call).await;
            if once {
                drop(grant);
                assert!(refused(program).await.contains("has ended"));
            } else {
                drop(program);
            }
            let mut byte = [0];
            let closed = timeout(HANG_BOUND, unlock.read(&mut byte)).await.unwrap();
            assert_eq!(closed.unwrap(), 0, "the store command ended");
            assert!(turn.login_server().is_ok(), "the turn is still running");
        }
    }
}
