//! Which of Codex's turns are doing this turn's work.
//!
//! A thread outlives a turn, and so can what Codex left going on it. An
//! agent Codex starts works on a thread of its own, on turns that name the
//! one they are for. A request is served only where it was made by a turn of
//! this account, and what is still going when the turn ends is stopped with
//! it.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use futures::future::{BoxFuture, Shared};
use futures::stream::FuturesUnordered;
use futures::{FutureExt, StreamExt};
use serde_json::{Value, json};
use swage_codex::{AppServerClient, ClientError, ServerEvent, Withdrawal};
use swage_core::secret_masking::RegisteredSecretValues;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::Instant;

/// The request that ends every command left running on a thread.
const STOP_COMMANDS: &str = "thread/backgroundTerminals/clean";

/// How often Codex is asked to stop one thing before that is given up.
const STOP_ATTEMPTS: u32 = 4;

/// How long the first refusal is waited on before asking again. Each later
/// one is waited on for as long again as the one before it.
const STOP_WAIT: Duration = Duration::from_millis(100);

/// How long a turn Codex has named and not begun is first waited on before
/// Codex is asked again to stop it, and the longest that wait grows to.
const BEGIN_WAIT: Duration = Duration::from_millis(20);
const LONGEST_BEGIN_WAIT: Duration = Duration::from_millis(250);

/// The Codex turns that have worked for one turn. Each copy is of the same
/// account.
#[derive(Clone, Default)]
pub(super) struct CodexTurns {
    account: Arc<Mutex<Account>>,
    /// Held while Codex is asked to stop, so that it is asked once for each.
    stopping: Arc<tokio::sync::Mutex<()>>,
    /// Told of each turn that comes onto the account, so that a stop under
    /// way takes it in.
    added: Arc<Notify>,
    /// Kept out of the log, where what Codex says can hold them.
    secrets: RegisteredSecretValues,
}

#[derive(Default)]
struct Account {
    /// By their id.
    turns: HashMap<String, CodexTurn>,
    client: Option<AppServerClient>,
    /// The thread the turn itself works on, where its agents' are told of
    /// too.
    thread_id: Option<String>,
    /// The turn Codex has been asked to start and has not answered for.
    starting: Option<Start>,
    /// The turn last asked for, once Codex has named it. The rest work for
    /// it, or did for one before it.
    asked_for: Option<String>,
    /// Whether a stop has gone on without that answer.
    given_up: bool,
    /// Whether Codex went, or named no turn, once it had been asked for one,
    /// so that nobody can say whether it began it.
    never_told: bool,
    /// What Codex said of the commands on each thread once it was asked to
    /// stop them. One it has not been asked about since a turn last began on
    /// it is not here.
    commands: BTreeMap<String, Commands>,
}

/// A turn Codex has been asked to start and has not answered for.
struct Start {
    answer: Starting,
    /// Takes the request back, where Codex has yet to be sent it.
    withdrawal: Option<Withdrawal>,
    /// Whether Codex has said that the turn began. It is on the account then.
    announced: bool,
}

struct CodexTurn {
    thread_id: String,
    /// Codex began it for an agent it had started.
    an_agent_s: bool,
    stands: Stands,
    /// Codex says that it ended with its work done, so no call of its model
    /// was cut off.
    completed: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stands {
    Running,
    /// Codex had named it, and would not stop it for as long as it had not
    /// said that it began.
    NotBegun,
    /// Codex was asked to stop it and would not, or went without saying.
    NotStopped,
    Over,
}

/// What became of the commands left running on a thread.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Commands {
    /// Codex says that it stopped them.
    Stopped,
    /// It would not, or went without saying: a command can outlive it.
    NotStopped,
}

/// The id of a turn Codex was asked to start, or why there is none.
pub(super) type Starting = Shared<BoxFuture<'static, Result<String, NotStarted>>>;

/// Why Codex named no turn it had started, in words that can follow "Codex
/// did not finish the turn".
#[derive(Clone, Debug)]
pub(super) enum NotStarted {
    /// It would not start one.
    Refused(String),
    /// It may have started one all the same.
    Unsure(String),
}

/// What Codex has not stopped of the work it was asked to stop.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct GoesOn {
    pub(super) turns: Vec<String>,
    /// The threads whose commands it would not stop, or has yet to be asked
    /// about.
    pub(super) commands_on: Vec<String>,
    /// Whether it has not said that it began a turn it was asked for, nor
    /// that it did not.
    pub(super) may_have_started: bool,
}

impl GoesOn {
    pub(super) fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// The turn `params` is about.
pub(super) fn turn_id(params: &Value) -> Option<&str> {
    params
        .get("turnId")
        .or_else(|| params.pointer("/turn/id"))?
        .as_str()
}

/// `error` in words that can follow "Codex did not finish the turn".
pub(super) fn why(error: ClientError) -> String {
    match error {
        ClientError::Rpc { message, .. } => message,
        ClientError::Closed => "it stopped before finishing".to_owned(),
        ClientError::Withdrawn => "it was stopped before it was asked".to_owned(),
        error => error.to_string(),
    }
}

impl Account {
    fn add(&mut self, thread_id: &str, turn_id: &str, an_agent_s: bool) {
        if self.turns.contains_key(turn_id) {
            return;
        }
        let turn = CodexTurn {
            thread_id: thread_id.to_owned(),
            an_agent_s,
            stands: Stands::Running,
            completed: false,
        };
        self.turns.insert(turn_id.to_owned(), turn);
        self.commands.remove(thread_id);
    }

    /// The turn Codex has been asked for, while it has said neither that it
    /// began nor what became of the request.
    fn unheard_start(&self) -> Option<&Start> {
        self.starting.as_ref().filter(|start| !start.announced)
    }

    /// Take the turn Codex says has begun on `thread_id` for the one it has
    /// been asked for there and has not answered for. Codex runs one turn on
    /// a thread at a time. Should its answer name another, that one is the
    /// turn asked for, and this one is stopped with the rest.
    fn announced(&mut self, thread_id: &str, turn_id: &str) {
        if self.unheard_start().is_none()
            || self.thread_id.as_deref() != Some(thread_id)
            || self.turns.contains_key(turn_id)
        {
            return;
        }
        self.add(thread_id, turn_id, false);
        self.asked_for = Some(turn_id.to_owned());
        if let Some(start) = &mut self.starting {
            start.announced = true;
        }
    }

    /// The threads Codex has still to be asked to stop something on.
    fn unasked(&self) -> BTreeSet<String> {
        self.turns
            .values()
            .filter(|turn| {
                turn.stands == Stands::Running || !self.commands.contains_key(&turn.thread_id)
            })
            .map(|turn| turn.thread_id.clone())
            .collect()
    }

    /// How many turns have begun on `thread_id`.
    fn begun_on(&self, thread_id: &str) -> usize {
        let turns = self.turns.values();
        turns.filter(|turn| turn.thread_id == thread_id).count()
    }

    fn any_not_begun(&self) -> bool {
        let mut turns = self.turns.values();
        turns.any(|turn| turn.stands == Stands::NotBegun)
    }

    /// Whether Codex may yet say that it began a turn it was asked for.
    fn may_yet_start(&self) -> bool {
        self.unheard_start().is_some() || self.any_not_begun()
    }

    fn goes_on(&self) -> GoesOn {
        let mut turns: Vec<_> = self
            .turns
            .iter()
            .filter(|(_, turn)| turn.stands != Stands::Over)
            .map(|(id, _)| id.clone())
            .collect();
        turns.sort_unstable();
        let threads: BTreeSet<_> = self.turns.values().map(|turn| &turn.thread_id).collect();
        let goes_on =
            |thread_id: &&String| self.commands.get(*thread_id) != Some(&Commands::Stopped);
        GoesOn {
            turns,
            commands_on: threads.into_iter().filter(goes_on).cloned().collect(),
            may_have_started: self.may_yet_start() || self.never_told,
        }
    }
}

impl CodexTurns {
    pub(super) fn new(secrets: RegisteredSecretValues) -> Self {
        Self {
            secrets,
            ..Self::default()
        }
    }

    fn account(&self) -> MutexGuard<'_, Account> {
        self.account
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// Ask Codex to start a turn on `thread_id`, and give its id. A turn
    /// Codex starts is on the account however late it says so, whether or not
    /// anyone still waits for it, so one started as the person stopped is
    /// stopped too.
    pub(super) fn start(
        &self,
        client: &AppServerClient,
        thread_id: &str,
        params: Value,
    ) -> Starting {
        let (turns, thread_id) = (self.clone(), thread_id.to_owned());
        let mut account = self.account();
        account.client = Some(client.clone());
        account.thread_id = Some(thread_id.clone());
        account.asked_for = None;
        let mut begun = client.turns_begun_on(&thread_id);
        let asked = client.ask("turn/start", params);
        let withdrawal = asked.as_ref().ok().map(swage_codex::Asked::withdrawal);
        let unsent = withdrawal.clone();
        let answer = async move {
            let answer = match asked {
                Ok(asked) => {
                    let mut answered = std::pin::pin!(asked.answered());
                    loop {
                        tokio::select! {
                            biased;
                            answer = &mut answered => break answer,
                            // Nobody may be reading what is said on the
                            // thread, and a stop goes by this too.
                            Some(turn_id) = begun.recv() => {
                                turns.account().announced(&thread_id, &turn_id);
                                turns.added.notify_one();
                            }
                        }
                    }
                }
                Err(error) => Err(error),
            };
            // Codex can go straight after it said that the turn began.
            while let Ok(turn_id) = begun.try_recv() {
                turns.account().announced(&thread_id, &turn_id);
            }
            let started = match answer {
                Ok(started) => started
                    .pointer("/turn/id")
                    .or_else(|| started.get("turnId"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .ok_or_else(|| NotStarted::Unsure("it named no turn".to_owned())),
                Err(error @ (ClientError::Rpc { .. } | ClientError::Withdrawn)) => {
                    Err(NotStarted::Refused(why(error)))
                }
                // Codex went before it was sent the request.
                Err(error) if unsent.is_none_or(|request| request.withdraw()) => {
                    Err(NotStarted::Refused(why(error)))
                }
                Err(error) => Err(NotStarted::Unsure(why(error))),
            };
            let given_up = {
                let mut account = turns.account();
                let announced = account.starting.take().is_some_and(|start| start.announced);
                match &started {
                    Ok(id) => {
                        account.add(&thread_id, id, false);
                        account.asked_for = Some(id.clone());
                    }
                    Err(NotStarted::Unsure(_)) => account.never_told |= !announced,
                    Err(NotStarted::Refused(_)) => {}
                }
                std::mem::take(&mut account.given_up)
            };
            turns.added.notify_one();
            // Nobody else is left to stop it.
            if given_up && started.is_ok() {
                tokio::spawn(async move { turns.stop().await });
            }
            started
        }
        .boxed()
        .shared();
        account.starting = Some(Start {
            answer: answer.clone(),
            withdrawal,
            announced: false,
        });
        tokio::spawn(answer.clone());
        answer
    }

    /// Note the turn asked for as Codex says that it began, a turn started on
    /// behalf of one of these, and one that has ended.
    pub(super) fn note(&self, notification: &ServerEvent) {
        let params = &notification.params;
        let mut account = self.account();
        match notification.method.as_str() {
            "turn/started" => {
                if let Some(thread_id) = params["threadId"].as_str()
                    && let Some(turn_id) = turn_id(params)
                {
                    account.announced(thread_id, turn_id);
                    let root = params.pointer("/turn/rootTurnId").and_then(Value::as_str);
                    if root.is_some_and(|root| account.turns.contains_key(root)) {
                        account.add(thread_id, turn_id, true);
                    }
                    self.added.notify_one();
                }
            }
            "turn/completed" => {
                if let Some(turn) = turn_id(params).and_then(|id| account.turns.get_mut(id)) {
                    turn.stands = Stands::Over;
                    turn.completed = params.pointer("/turn/status") == Some(&"completed".into());
                }
            }
            _ => {}
        }
    }

    /// Whether `params` is about one of these turns, on its own thread.
    pub(super) fn include(&self, params: &Value) -> bool {
        let account = self.account();
        turn_id(params)
            .and_then(|id| account.turns.get(id))
            .is_some_and(|turn| params["threadId"] == turn.thread_id.as_str())
    }

    /// Whether `params` is about the turn Codex was last asked to start, and
    /// not one that works for it.
    pub(super) fn is_asked_for(&self, params: &Value) -> bool {
        self.include(params) && self.account().asked_for.as_deref() == turn_id(params)
    }

    /// Whether `params` is about a turn Codex began for an agent it had
    /// started.
    pub(super) fn is_an_agent_s(&self, params: &Value) -> bool {
        let account = self.account();
        turn_id(params)
            .and_then(|id| account.turns.get(id))
            .is_some_and(|turn| turn.an_agent_s)
    }

    /// Whether an agent Codex started was cut off, or is about to be, and so
    /// can have made a call that Codex never tells of.
    pub(super) fn any_agent_cut_off(&self) -> bool {
        let account = self.account();
        let mut turns = account.turns.values();
        turns.any(|turn| turn.an_agent_s && !turn.completed)
    }

    /// Whether any of these turns has yet to end or be asked to, or may have
    /// begun.
    pub(super) fn any_at_work(&self) -> bool {
        let account = self.account();
        let mut turns = account.turns.values();
        account.unheard_start().is_some() || turns.any(|turn| turn.stands == Stands::Running)
    }

    /// Whether Codex has still to be asked to stop any of these turns, or the
    /// commands on any of their threads.
    pub(super) fn any_unasked(&self) -> bool {
        !self.account().unasked().is_empty()
    }

    /// What Codex has not stopped of what it was asked to.
    pub(super) fn goes_on(&self) -> GoesOn {
        self.account().goes_on()
    }

    /// Whether Codex has yet to say anything of a turn it was asked for.
    pub(super) fn awaits_a_start(&self) -> bool {
        self.account().unheard_start().is_some()
    }

    /// Whether a turn it was asked for may yet be heard to have begun, or was
    /// since it was last asked to stop.
    pub(super) fn may_yet_start(&self) -> bool {
        let account = self.account();
        account.may_yet_start() || !account.unasked().is_empty()
    }

    /// Have the next stop ask again for what Codex would not stop because it
    /// had not begun it.
    pub(super) fn ask_again_of_what_had_not_begun(&self) {
        for turn in self.account().turns.values_mut() {
            if turn.stands == Stands::NotBegun {
                turn.stands = Stands::Running;
            }
        }
    }

    /// Resolves once Codex has said that the turn it was asked for began, or
    /// what became of the request, however long it takes.
    pub(super) async fn no_start_awaited(&self) {
        loop {
            let unheard = self
                .account()
                .unheard_start()
                .map(|start| start.answer.clone());
            let Some(answer) = unheard else { return };
            tokio::select! {
                // What came of it is on the account.
                _ = answer => return,
                () = self.added.notified() => {}
            }
        }
    }

    /// Whether Codex has said that nothing of these turns goes on on
    /// `thread_id`, their commands included.
    pub(super) fn are_stopped_on(&self, thread_id: &str) -> bool {
        let account = self.account();
        account.commands.get(thread_id) == Some(&Commands::Stopped)
            && account
                .turns
                .values()
                .all(|turn| turn.thread_id != thread_id || turn.stands == Stands::Over)
    }

    /// Stop what is still going: every turn that has not ended, and every
    /// command left running on their threads. Codex is asked about every
    /// thread at once, one that comes to be known meanwhile included, and
    /// about a turn it has yet to say it began as soon as it says so: one it
    /// is slow to answer for holds up no other, and one it has yet to be asked
    /// for it is not asked for. What it has answered for already it is not
    /// asked again. Dropped before it is done, it leaves the rest to the next.
    /// Gives what goes on all the same.
    pub(super) async fn stop(&self) -> GoesOn {
        self.begin_stop();
        let _one_at_a_time = self.stopping.lock().await;
        let client = self.account().client.clone();
        let Some(client) = &client else {
            return GoesOn::default();
        };
        let mut start_told = std::pin::pin!(self.start_told(client));
        let mut awaits_start = true;
        let mut asking = FuturesUnordered::new();
        let mut in_hand = BTreeSet::new();
        loop {
            let unasked = {
                let mut account = self.account();
                if account
                    .starting
                    .as_ref()
                    .is_some_and(|start| start.announced)
                {
                    // The turn is known, so its answer is not waited for.
                    account.given_up = true;
                    awaits_start = false;
                }
                account.unasked()
            };
            for thread_id in unasked {
                if in_hand.insert(thread_id.clone()) {
                    asking.push(self.stop_on(client, thread_id));
                }
            }
            if asking.is_empty() && !awaits_start {
                return self.goes_on();
            }
            tokio::select! {
                Some(thread_id) = asking.next() => {
                    in_hand.remove(&thread_id);
                }
                () = &mut start_told, if awaits_start => awaits_start = false,
                () = self.added.notified() => {}
            }
        }
    }

    /// [`Self::stop`], which goes on where nobody waits for its end any more:
    /// what Codex has been asked is not to be asked again.
    pub(super) fn stop_apart(&self) -> JoinHandle<GoesOn> {
        // Now, and not once the task is run.
        self.begin_stop();
        let turns = self.clone();
        tokio::spawn(async move { turns.stop().await })
    }

    /// Take back a request for a turn that Codex has yet to be sent, and have
    /// whoever listens to these turns know, among what Codex says, from where
    /// on it may tell of what it was stopped at.
    fn begin_stop(&self) {
        let account = self.account();
        if let Some(withdrawal) = account
            .starting
            .as_ref()
            .and_then(|start| start.withdrawal.as_ref())
        {
            withdrawal.withdraw();
        }
        if let (Some(client), Some(thread_id)) = (&account.client, &account.thread_id) {
            client.mark_stop(thread_id);
        }
    }

    /// Wait for Codex to say whether it began the turn it was asked for, for
    /// as long as an answer may take. A stop after one that gave up does not
    /// wait again.
    async fn start_told(&self, client: &AppServerClient) {
        let starting = {
            let account = self.account();
            let start = account.starting.as_ref();
            start
                .filter(|_| !account.given_up)
                .map(|start| start.answer.clone())
        };
        if let Some(starting) = starting
            && tokio::time::timeout(client.time_limit(), starting)
                .await
                .is_err()
        {
            let mut account = self.account();
            // One that has answered since is on the account.
            account.given_up = account.starting.is_some();
        }
    }

    /// Stop what goes on on `thread_id`, which this gives back: its turns
    /// and, at the same time, its commands, since one that does harm is not
    /// to wait for a turn Codex is slow to stop. An interrupted turn leaves
    /// its commands behind it and may have begun another until it was, so
    /// Codex is asked for those once more, and its word on them is taken
    /// from that.
    async fn stop_on(&self, client: &AppServerClient, thread_id: String) -> String {
        let (running, begun) = {
            let account = self.account();
            let running: Vec<_> = account
                .turns
                .iter()
                .filter(|(_, turn)| turn.thread_id == thread_id && turn.stands == Stands::Running)
                .map(|(id, _)| id.clone())
                .collect();
            (running, account.begun_on(&thread_id))
        };
        let on_thread = json!({ "threadId": thread_id });
        if !running.is_empty() {
            let interrupted = running
                .into_iter()
                .map(|turn_id| self.interrupt(client, &thread_id, turn_id));
            let mut interrupted = std::pin::pin!(futures::future::join_all(interrupted));
            let mut cleaned = std::pin::pin!(client.request(STOP_COMMANDS, on_thread.clone()));
            let mut cleaning = true;
            loop {
                tokio::select! {
                    biased;
                    _ = &mut interrupted => break,
                    _ = &mut cleaned, if cleaning => cleaning = false,
                }
            }
        }
        let commands = match self.ask_to_stop(client, STOP_COMMANDS, on_thread).await {
            Ok(()) => Commands::Stopped,
            Err(_) => Commands::NotStopped,
        };
        let mut account = self.account();
        // A turn begun on it meanwhile may have left more, and is seen to
        // next.
        if account.begun_on(&thread_id) == begun {
            account.commands.insert(thread_id.clone(), commands);
        }
        thread_id
    }

    /// Have Codex interrupt one turn, and note whether it did. Codex names a
    /// turn a moment before it begins it, and says until then what it says of
    /// one that is over: that there is none to stop. So it is asked again
    /// until it has said that the turn began.
    async fn interrupt(&self, client: &AppServerClient, thread_id: &str, turn_id: String) {
        let params = json!({ "threadId": thread_id, "turnId": turn_id });
        let limit = Instant::now() + client.time_limit();
        let mut wait = BEGIN_WAIT;
        let stands = loop {
            // Looked at before asking: it may begin while Codex answers.
            let had_begun = client.has_announced(&turn_id);
            match self
                .ask_to_stop(client, "turn/interrupt", params.clone())
                .await
            {
                Ok(()) => break Stands::Over,
                Err(ClientError::Rpc { message, .. }) if is_over(&message) => {
                    if had_begun {
                        break Stands::Over;
                    }
                    if Instant::now() >= limit {
                        break Stands::NotBegun;
                    }
                }
                Err(_) => break Stands::NotStopped,
            }
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(LONGEST_BEGIN_WAIT);
        };
        // It may have ended by itself meanwhile.
        if let Some(turn) = self.account().turns.get_mut(&turn_id)
            && turn.stands == Stands::Running
        {
            turn.stands = stands;
        }
    }

    /// Ask Codex to stop something, again where it refuses for any reason but
    /// that there is nothing to stop.
    async fn ask_to_stop(
        &self,
        client: &AppServerClient,
        method: &str,
        params: Value,
    ) -> Result<(), ClientError> {
        let mut attempt = 1;
        loop {
            let error = match client.request(method, params.clone()).await {
                Ok(_) => return Ok(()),
                Err(error) => error,
            };
            // One that does not answer is not asked over and over while the
            // person waits.
            let ask_again = attempt < STOP_ATTEMPTS
                && matches!(&error, ClientError::Rpc { message, .. } if !is_over(message));
            if !ask_again {
                return Err(error);
            }
            let mut error = error.to_string();
            self.secrets.mask(&mut error);
            tracing::warn!(
                error,
                method,
                attempt,
                "Codex did not stop what it was asked to"
            );
            tokio::time::sleep(STOP_WAIT * attempt).await;
            attempt += 1;
        }
    }

    /// Has Codex stop these turns once what this gives is dropped, unless
    /// that is told the work ended by itself.
    pub(super) fn stopped_if_dropped(&self) -> StopsIfDropped {
        StopsIfDropped(Some(self.clone()))
    }
}

/// Has Codex stop the turns it holds, once dropped: at once, and with nobody
/// waiting on Codex's answer.
pub(super) struct StopsIfDropped(Option<CodexTurns>);

impl StopsIfDropped {
    pub(super) fn ended_by_itself(mut self) {
        self.0 = None;
    }
}

impl Drop for StopsIfDropped {
    fn drop(&mut self) {
        if let Some(turns) = self.0.take() {
            drop(turns.stop_apart());
        }
    }
}

/// Whether a refusal to stop a turn says that there is none to stop.
fn is_over(refusal: &str) -> bool {
    refusal.to_ascii_lowercase().contains("no active turn")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    /// Codex's end of the transport.
    struct Codex {
        asked: tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
        write: tokio::io::WriteHalf<tokio::io::DuplexStream>,
    }

    impl Codex {
        /// The next request, waited for as long as one can be owed.
        async fn asked(&mut self) -> Value {
            let line = tokio::time::timeout(Duration::from_secs(10), self.asked.next_line())
                .await
                .expect("Codex is asked for something more");
            serde_json::from_str(&line.unwrap().unwrap()).unwrap()
        }

        async fn answer(&mut self, request: &Value, with: Value) {
            let mut answer = with;
            answer["jsonrpc"] = "2.0".into();
            answer["id"] = request["id"].clone();
            let line = format!("{answer}\n");
            self.write.write_all(line.as_bytes()).await.unwrap();
        }

        /// Take the requests to stop `turn_id` and its thread's commands:
        /// both at once, and the commands again once the turn is over.
        async fn stops(&mut self, turn_id: &str) {
            let interrupt = self.asked().await;
            assert_eq!(interrupt["method"], "turn/interrupt");
            assert_eq!(interrupt["params"]["turnId"], turn_id);
            self.cleans("thread").await;
            self.answer(&interrupt, json!({"result":{}})).await;
            self.cleans("thread").await;
        }

        /// Take the request to stop the commands on `thread_id`.
        async fn cleans(&mut self, thread_id: &str) {
            let clean = self.asked().await;
            assert_eq!(clean["method"], STOP_COMMANDS);
            assert_eq!(clean["params"]["threadId"], thread_id);
            self.answer(&clean, json!({"result":{}})).await;
        }
    }

    /// What Codex says of the turn an agent of `late` works on.
    fn agent(method: &str) -> ServerEvent {
        ServerEvent {
            method: method.to_owned(),
            params: json!({
                "threadId": "agent-thread",
                "turn": { "id": "agent-turn", "rootTurnId": "late" },
            }),
        }
    }

    /// A Codex that has been asked to start a turn and has not answered, by
    /// a turn that no longer waits for it. A request is waited on for `limit`.
    async fn asked_to_start(limit: Duration) -> (CodexTurns, Codex, Value) {
        let (ours, codex) = tokio::io::duplex(64 * 1024);
        let (read, write) = tokio::io::split(ours);
        let client = AppServerClient::new(write, read, limit);
        let (read, write) = tokio::io::split(codex);
        let mut codex = Codex {
            asked: BufReader::new(read).lines(),
            write,
        };
        let turns = CodexTurns::default();
        drop(turns.start(&client, "thread", json!({})));
        let start = codex.asked().await;
        assert_eq!(start["method"], "turn/start");
        (turns, codex, start)
    }

    fn started() -> Value {
        json!({"result":{"turn":{"id":"late"}}})
    }

    /// A Stop while Codex is still being asked to start a turn waits for its
    /// answer and stops the turn it names, which would otherwise go on with
    /// nobody listening.
    #[tokio::test]
    async fn a_turn_codex_starts_as_the_person_stops_is_stopped() {
        let (turns, mut codex, start) = asked_to_start(Duration::from_secs(5)).await;
        let stopping = tokio::spawn(async move { turns.stop().await });
        codex.answer(&start, started()).await;
        codex.stops("late").await;
        assert!(stopping.await.unwrap().is_empty());
    }

    /// A stop that is dropped while it waits, as one for access taken away
    /// is by the person's own Stop, leaves what it had not stopped to the
    /// next.
    #[tokio::test]
    async fn what_a_dropped_stop_was_waiting_for_the_next_one_stops() {
        let (turns, mut codex, start) = asked_to_start(Duration::from_secs(5)).await;
        let dropped = tokio::time::timeout(Duration::from_millis(100), turns.stop()).await;
        assert!(dropped.is_err(), "Codex has not said what it started");
        let stopping = tokio::spawn(async move { turns.stop().await });
        tokio::task::yield_now().await;
        codex.answer(&start, started()).await;
        codex.stops("late").await;
        assert!(stopping.await.unwrap().is_empty());
    }

    /// A command that does harm on one thread is stopped while Codex still
    /// hangs over the turn of another.
    #[tokio::test]
    async fn a_thread_codex_does_not_answer_for_holds_up_no_other() {
        let (turns, mut codex, start) = asked_to_start(Duration::from_secs(60)).await;
        codex.answer(&start, started()).await;
        turns.no_start_awaited().await;
        turns.note(&agent("turn/started"));
        let stopping = tokio::spawn(async move { turns.stop().await });
        let (mut cleaned, mut agent_s_commands) = (0, false);
        while cleaned < 2 || !agent_s_commands {
            let request = codex.asked().await;
            let of_the_agent = request["params"]["threadId"] == "agent-thread";
            if request["method"] == STOP_COMMANDS {
                if of_the_agent {
                    agent_s_commands = true;
                } else {
                    cleaned += 1;
                }
            }
            // Nothing asked for the agent is ever answered.
            if !of_the_agent {
                codex.answer(&request, json!({"result":{}})).await;
            }
        }
        assert!(!stopping.is_finished(), "the agent may still be at work");
        stopping.abort();
    }

    /// An agent may do all its work while the rest is being stopped, and
    /// leave a command behind it all the same.
    #[tokio::test]
    async fn the_commands_of_an_agent_that_came_and_went_during_a_stop_are_stopped() {
        let (turns, mut codex, start) = asked_to_start(Duration::from_secs(5)).await;
        codex.answer(&start, started()).await;
        turns.no_start_awaited().await;
        let stopping = tokio::spawn({
            let turns = turns.clone();
            async move { turns.stop().await }
        });
        let interrupt = codex.asked().await;
        assert_eq!(interrupt["method"], "turn/interrupt");
        turns.note(&agent("turn/started"));
        turns.note(&agent("turn/completed"));
        codex.answer(&interrupt, json!({"result":{}})).await;
        let mut agent_s_commands = false;
        while !agent_s_commands {
            let request = codex.asked().await;
            assert_eq!(request["method"], STOP_COMMANDS);
            agent_s_commands = request["params"]["threadId"] == "agent-thread";
            codex.answer(&request, json!({"result":{}})).await;
        }
        // Whatever is still asked for is the first thread's own.
        let rest = tokio::spawn(async move {
            loop {
                let request = codex.asked().await;
                codex.answer(&request, json!({"result":{}})).await;
            }
        });
        assert!(stopping.await.unwrap().is_empty());
        rest.abort();
        assert!(!turns.any_unasked());
        assert!(turns.are_stopped_on("agent-thread") && turns.are_stopped_on("thread"));
    }

    /// Take a request to interrupt the turn, and answer that there is none.
    async fn finds_none_to_stop(codex: &mut Codex) {
        loop {
            let request = codex.asked().await;
            if request["method"] == STOP_COMMANDS {
                codex.answer(&request, json!({"result":{}})).await;
                continue;
            }
            assert_eq!(request["method"], "turn/interrupt");
            let refusal = json!({"error":{"code":-32600,"message":"no active turn to interrupt"}});
            return codex.answer(&request, refusal).await;
        }
    }

    async fn says_it_began(codex: &mut Codex) {
        let began = json!({"jsonrpc":"2.0","method":"turn/started","params":{
            "threadId":"thread","turn":{"id":"late"}
        }});
        let line = format!("{began}\n");
        codex.write.write_all(line.as_bytes()).await.unwrap();
    }

    /// Codex names a turn a moment before it can stop it, and says meanwhile
    /// that there is none.
    #[tokio::test]
    async fn a_turn_codex_has_named_and_not_begun_is_asked_for_until_it_is_stopped() {
        let (turns, mut codex, start) = asked_to_start(Duration::from_secs(10)).await;
        codex.answer(&start, started()).await;
        turns.no_start_awaited().await;
        let stopping = tokio::spawn(async move { turns.stop().await });
        for _ in 0..6 {
            finds_none_to_stop(&mut codex).await;
        }
        says_it_began(&mut codex).await;
        let interrupt = codex.asked().await;
        assert_eq!(interrupt["method"], "turn/interrupt");
        codex.answer(&interrupt, json!({"result":{}})).await;
        codex.cleans("thread").await;
        assert!(stopping.await.unwrap().is_empty());
    }

    /// Once Codex has said that a turn began, there is none to stop only where
    /// it is over.
    #[tokio::test]
    async fn a_turn_that_began_and_is_not_there_to_stop_is_over() {
        let (turns, mut codex, start) = asked_to_start(Duration::from_secs(10)).await;
        says_it_began(&mut codex).await;
        codex.answer(&start, started()).await;
        turns.no_start_awaited().await;
        let stopping = tokio::spawn(async move { turns.stop().await });
        let interrupt = codex.asked().await;
        assert_eq!(interrupt["method"], "turn/interrupt");
        codex.cleans("thread").await;
        let refusal = json!({"error":{"code":-32600,"message":"no active turn to interrupt"}});
        codex.answer(&interrupt, refusal).await;
        // The commands again, and not the turn.
        codex.cleans("thread").await;
        assert!(stopping.await.unwrap().is_empty());
    }

    /// One Codex never says it began is not said to have been stopped, and is
    /// asked for again by a later stop.
    #[tokio::test]
    async fn a_turn_codex_never_says_it_began_may_still_begin() {
        let (turns, mut codex, start) = asked_to_start(Duration::from_millis(300)).await;
        codex.answer(&start, started()).await;
        turns.no_start_awaited().await;
        let answering = tokio::spawn(async move {
            // The stop gives up while this waits to be asked again.
            let _ = tokio::time::timeout(Duration::from_secs(1), async {
                loop {
                    finds_none_to_stop(&mut codex).await;
                }
            })
            .await;
            codex
        });
        assert!(turns.stop().await.may_have_started);
        let mut codex = answering.await.unwrap();
        turns.ask_again_of_what_had_not_begun();
        let stopping = tokio::spawn(async move { turns.stop().await });
        says_it_began(&mut codex).await;
        codex.stops("late").await;
        assert!(stopping.await.unwrap().is_empty());
    }

    /// Codex's own word that a turn began is enough to stop it by, whoever
    /// reads what it says, and an answer that then comes changes nothing.
    #[tokio::test]
    async fn a_turn_codex_announced_is_stopped_before_it_is_answered_for() {
        let (turns, mut codex, start) = asked_to_start(Duration::from_secs(60)).await;
        says_it_began(&mut codex).await;
        let stopping = tokio::spawn({
            let turns = turns.clone();
            async move { turns.stop().await }
        });
        codex.stops("late").await;
        let stopped = tokio::time::timeout(Duration::from_secs(5), stopping).await;
        let goes_on = stopped.expect("no answer is waited for").unwrap();
        assert!(goes_on.is_empty(), "{goes_on:?}");
        codex.answer(&start, started()).await;
        turns.no_start_awaited().await;
        assert!(turns.stop().await.is_empty());
    }

    /// A request that Codex has yet to be sent is not sent once the turn is
    /// stopped: Codex would do the work with nobody there to hear of it.
    #[tokio::test]
    async fn a_start_still_waiting_to_be_sent_is_withdrawn() {
        let (ours, codex) = tokio::io::duplex(1024);
        let (read, write) = tokio::io::split(ours);
        let client = AppServerClient::new(write, read, Duration::from_secs(60));
        // More than Codex takes in before it reads.
        client
            .notify("filler", json!({ "text": "x".repeat(4096) }))
            .unwrap();
        tokio::task::yield_now().await;
        let turns = CodexTurns::default();
        let starting = turns.start(&client, "thread", json!({}));
        tokio::task::yield_now().await;
        let stopped = tokio::time::timeout(Duration::from_secs(5), turns.stop()).await;
        assert!(stopped.expect("nothing is waited for").is_empty());
        assert!(matches!(starting.await, Err(NotStarted::Refused(_))));
        client.notify("last", json!({})).unwrap();
        let (read, _write) = tokio::io::split(codex);
        let mut sent = BufReader::new(read).lines();
        let mut methods = Vec::new();
        while methods.last().is_none_or(|method| method != "last") {
            let line = sent.next_line().await.unwrap().unwrap();
            let frame: Value = serde_json::from_str(&line).unwrap();
            methods.push(frame["method"].as_str().unwrap().to_owned());
        }
        assert_eq!(methods, ["filler", "last"]);
    }

    /// Nobody waits for ever for Codex to say whether it has begun, and what
    /// it says it began after that is stopped as it says so.
    #[tokio::test]
    async fn a_turn_codex_says_it_started_once_the_stop_has_given_up_is_stopped() {
        let (turns, mut codex, start) = asked_to_start(Duration::from_secs(1)).await;
        assert!(!turns.stop().await.is_empty(), "it may still be at work");
        codex.answer(&start, started()).await;
        codex.stops("late").await;
    }
}
