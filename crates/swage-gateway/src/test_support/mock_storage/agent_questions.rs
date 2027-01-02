use super::*;
use swage_storage::agent_questions::{
    AgentQuestionStore, AskingTurn, Change, Changed, ChangedIn, Record, Refused, RemovedCopy,
    Scope, TakingCall, ending,
};

impl InMemoryDb {
    fn refresh_questions(&mut self, now: chrono::DateTime<chrono::Utc>) {
        let mut questions = std::mem::take(&mut self.agent_questions);
        questions.retain_mut(|row| {
            let Some(turn) = self.turns.get(&row.view.turn_id) else {
                return false;
            };
            let state = self.ending_of(turn);
            let became = |call: Uuid| {
                let status = self
                    .tool_calls
                    .iter()
                    .find(|record| record.id == call)
                    .and_then(|record| record.status.as_deref());
                Ok::<_, std::convert::Infallible>(match status {
                    None => TakingCall::Running,
                    Some("success") => TakingCall::Returned,
                    Some(_) => TakingCall::Lost,
                })
            };
            let Ok(_) = row.account_for_taken(state.is_terminal(), became);
            row.refresh(&state, now);
            true
        });
        self.agent_questions = questions;
    }

    fn ending_of(&self, turn: &swage_storage::Turn) -> TurnState {
        let stopped = self.audit_events.iter().any(|event| {
            event.entity_kind == "turn"
                && event.entity_id == turn.id.to_string()
                && event.event_kind == swage_storage::TURN_STOP_REQUESTED
                && event.created_at >= turn.created_at
        });
        ending(turn.state.clone(), turn.failure_message.as_deref(), stopped)
    }

    /// As the store does in the write that saves a message sent in place of
    /// an answer.
    pub(super) fn let_go(&mut self, thread: Uuid, options: &swage_storage::QueuedTurnOptions) {
        self.refresh_questions(chrono::Utc::now());
        for row in &mut self.agent_questions {
            let live = self
                .turns
                .get(&row.view.turn_id)
                .is_some_and(|turn| !turn.state.is_terminal());
            let meant = live && options.lets_go_of(row.view.turn_id);
            if meant && row.view.thread_id == thread && row.open() && row.holds_call() {
                row.let_go();
            }
        }
    }
}

#[async_trait]
impl AgentQuestionStore for MockStorage {
    async fn agent_questions(&self, scope: Scope) -> Result<Vec<Record>, StorageError> {
        let mut db = self.db.lock().await;
        db.refresh_questions(chrono::Utc::now());
        Ok(db
            .agent_questions
            .iter()
            .filter(|row| match &scope {
                Scope::Chat(chat) => row.chats.iter().any(|copy| &copy.chat == chat),
                Scope::Open => row.open(),
                Scope::Session(id) => row.view.session_id == *id,
                Scope::Thread(id) => row.view.thread_id == *id,
                Scope::Turn(id) => row.view.turn_id == *id,
                Scope::One(id) => row.view.id == *id,
                Scope::PendingDelivery => !row.arrivals.is_empty(),
            })
            .cloned()
            .collect())
    }

    async fn change_agent_questions(&self, mut change: Change) -> Result<Changed, StorageError> {
        let mut db = self.db.lock().await;
        let now = chrono::Utc::now();
        db.refresh_questions(now);
        let turn = match change.made_in() {
            ChangedIn::Turn(turn) => Some(turn),
            ChangedIn::TurnOf(id) => db
                .agent_questions
                .iter()
                .find(|row| row.view.id == id)
                .map(|row| row.view.turn_id),
        };
        let Some(t) = turn.and_then(|turn| db.turns.get(&turn)) else {
            return Ok(Err(Refused::Closed));
        };
        let session_id = db.threads[&t.thread_id].session_id;
        let owner = AskingTurn {
            next_number: db
                .agent_questions
                .iter()
                .filter(|row| row.view.session_id == session_id)
                .map(|row| row.number)
                .max()
                .unwrap_or_default()
                + 1,
            session_id,
            thread_id: t.thread_id,
            turn_id: t.id,
            agent_id: t.agent_id.clone(),
            state: db.ending_of(t),
        };
        let rows: Vec<_> = db
            .agent_questions
            .iter()
            .filter(|row| row.view.thread_id == owner.thread_id)
            .cloned()
            .collect();
        change.mask(|s| {
            self.secret_values.mask(s);
        });
        let holds = matches!(change, Change::Edit { hold: true, .. });
        let mut result = owner.apply(&rows, change, now);
        if let Ok(changed) = &mut result {
            let unread = db.turn_queue.iter().any(|input| {
                input.thread_id == owner.thread_id
                    && input
                        .turn_options
                        .as_ref()
                        .is_some_and(|o| o.lets_go_of(owner.turn_id))
            });
            for row in changed.iter_mut().filter(|row| row.holds_call()) {
                if holds && unread {
                    row.let_go();
                }
            }
            for row in &*changed {
                if let Some(old) = db
                    .agent_questions
                    .iter_mut()
                    .find(|q| q.view.id == row.view.id)
                {
                    old.clone_from(row);
                } else {
                    db.agent_questions.push(row.clone());
                }
            }
        }
        Ok(result)
    }

    async fn removed_question_copies(
        &self,
        _: &swage_storage::PendingChannelOrigin,
    ) -> Result<Vec<RemovedCopy>, StorageError> {
        Ok(Vec::new())
    }
}
