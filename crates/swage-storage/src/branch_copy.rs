//! What a branch keeps of a copied turn, for every store that branches.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use swage_core::{CompactToolReplay, tool_result_reference};
use uuid::Uuid;

use crate::model::{ConversationStretch, InboundAudit};

/// Write times survive a branch so that a further cut through that
/// branch sees the texts that existed at the original point in time.
#[derive(Clone)]
pub struct WrittenStretch {
    pub stretch: ConversationStretch,
    pub written_at: DateTime<Utc>,
    pub account_written_at: Option<DateTime<Utc>>,
}

impl WrittenStretch {
    pub fn new(stretch: ConversationStretch) -> Self {
        let written_at = Utc::now();
        Self {
            written_at,
            account_written_at: stretch.account.as_ref().map(|_| written_at),
            stretch,
        }
    }

    /// Stop at the first missing stretch. Every later account depends
    /// on all of the preceding summaries.
    pub fn into_branch(
        mut self,
        thread_id: Uuid,
        through: DateTime<Utc>,
        turns: &HashMap<Uuid, Uuid>,
        records: &HashMap<Uuid, Uuid>,
    ) -> Option<Self> {
        if self.written_at > through {
            return None;
        }
        self.stretch.thread_id = thread_id;
        self.stretch.turn_id = *turns.get(&self.stretch.turn_id)?;
        for id in &mut self.stretch.covered {
            *id = *records.get(id)?;
        }
        self.stretch.follows = self
            .stretch
            .follows
            .and_then(|id| records.get(&id).copied());
        if self.account_written_at.is_some_and(|time| time > through) {
            self.stretch.account = None;
            self.account_written_at = None;
        }
        Some(self)
    }
}

/// The input a branch turn keeps when the cut falls inside a batched request.
///
/// Queued requests record the batch as joined input and its individual
/// messages in order, so a cut through the batch keeps only its prefix:
/// `inputs` are the retained person-facing request texts in order, each
/// marked with whether a person wrote it. The audit's rewrites are indexed
/// by person-authored input and are cut to the retained ones; the aggregate
/// hook names cannot be attributed to a retained message and are dropped.
pub fn retained_batch_input(
    inputs: &[(&str, bool)],
    audit: Option<InboundAudit>,
) -> (Option<String>, Option<InboundAudit>) {
    if inputs.is_empty() {
        return (None, None);
    }
    let canonical_input = inputs
        .iter()
        .map(|(content, _)| *content)
        .collect::<Vec<_>>()
        .join("\n\n");
    let audit = audit.map(|mut audit| {
        audit.canonical_input.clone_from(&canonical_input);
        audit
            .submitted_inputs
            .truncate(inputs.iter().filter(|(_, by_person)| *by_person).count());
        audit.modified_by_hooks.clear();
        audit
    });
    (Some(canonical_input), audit)
}

/// A copied tool call's model replay, with its full-result reference pointed
/// at the branch's copy of the call. A replay that is not a compact envelope
/// is kept as it is.
pub fn branch_model_replay(
    stored: String,
    child_turn_id: &str,
    call_id: &str,
    record_id: Uuid,
) -> String {
    let (account, envelope) = match stored.rsplit_once('\n') {
        Some((account, envelope)) => (Some(account), envelope),
        None => (None, stored.as_str()),
    };
    let Ok(mut replay) = serde_json::from_str::<CompactToolReplay>(envelope) else {
        return stored;
    };
    replay.full_result_ref = Some(tool_result_reference(
        child_turn_id,
        call_id,
        Some(record_id),
    ));
    let envelope = replay.to_stable_json();
    match account {
        Some(account) => format!("{account}\n{envelope}"),
        None => envelope,
    }
}
