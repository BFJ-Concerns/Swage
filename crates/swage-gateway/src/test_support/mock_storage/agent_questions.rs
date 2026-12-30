use super::*;
use swage_storage::agent_questions::{
    AgentQuestionStore, AskingTurn, Change, Changed, Record, Refused, Scope,
};

impl InMemoryDb {
    fn refresh_questions(&mut self, now: chrono::DateTime<chrono::Utc>) {
        self.agent_questions.retain_mut(|row| {
            let Some(turn) = self.turns.get(&row.view.turn_id) else {
                return false;
            };
            row.refresh(&turn.state, now);
            true
        });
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
            .filter(|row| match scope {
                Scope::Open => row.open(),
                Scope::Thread(id) => row.view.thread_id == id,
                Scope::Turn(id) => row.view.turn_id == id,
                Scope::One(id) => row.view.id == id,
                Scope::PendingDelivery => !row.arrivals.is_empty(),
            })
            .cloned()
            .collect())
    }

    async fn change_agent_questions(
        &self,
        turn: Uuid,
        mut change: Change,
    ) -> Result<Changed, StorageError> {
        let mut db = self.db.lock().await;
        let now = chrono::Utc::now();
        db.refresh_questions(now);
        let Some(t) = db.turns.get(&turn) else {
            return Ok(Err(Refused::Closed));
        };
        let owner = AskingTurn {
            session_id: db.threads[&t.thread_id].session_id,
            thread_id: t.thread_id,
            turn_id: turn,
            agent_id: t.agent_id.clone(),
            state: t.state.clone(),
        };
        let rows: Vec<_> = db
            .agent_questions
            .iter()
            .filter(|row| row.view.turn_id == turn)
            .cloned()
            .collect();
        change.mask(|s| {
            self.secret_values.mask(s);
        });
        let result = owner.apply(&rows, change, now);
        if let Ok(changed) = &result {
            for row in changed {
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
}
