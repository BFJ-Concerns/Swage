//! What the person puts on the list of what waits for their yes while turns
//! run.
//!
//! To say that a thing waits is to mean from now on: the yeses given before
//! are forgotten, one no work has taken up yet among them, and a turn that has
//! the thing loses it at its next use. A
//! turn runs under the configuration it was started with, so what is listed
//! after that is kept here for the turns already running
//! ([`TurnAccess::list`]). A login has a mark of its own (`crate::login`).

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use swage_protocol::client::question::{QuestionSubject, RememberedAnswer, RememberedFor};
use swage_protocol::client::resource::{Resource, ResourceItem, WaitsForYes};
use swage_protocol::client::security_settings::SettingsScope;
use uuid::Uuid;

use super::{TurnAccess, held_back, tool_named};
use crate::error::ApiError;
use crate::state::AppState;

/// How long before its account is made a turn may have read the configuration
/// it runs under.
const STARTING: Duration = Duration::from_secs(60);

/// What was listed since the gateway started, for the turns that were running.
#[derive(Clone, Default)]
pub(crate) struct ListedMeanwhile(Arc<Mutex<Vec<Listing>>>);

#[derive(Clone)]
struct Listing {
    scope: SettingsScope,
    entries: Vec<WaitsForYes>,
    tools: Vec<String>,
    at: Instant,
    /// Those of them the person has taken off the list again. What they
    /// ended stays ended, and nothing waits by them any more.
    off_again: (Vec<WaitsForYes>, Vec<String>),
}

impl Listing {
    /// Whether it holds a turn of `agent_id` in `topic_id`.
    fn reaches(&self, topic_id: Option<Uuid>, agent_id: &str) -> bool {
        match &self.scope {
            SettingsScope::Install => true,
            SettingsScope::Topic { topic_id: of } => topic_id == Some(*of),
            SettingsScope::Agent {
                agent_id: agent,
                topic_id: of,
            } => agent == agent_id && (of.is_none() || *of == topic_id),
        }
    }

    fn things(&self, state: &AppState) -> Vec<Resource> {
        things(state, &self.entries, &self.tools)
    }
}

fn things(state: &AppState, entries: &[WaitsForYes], tools: &[String]) -> Vec<Resource> {
    entries
        .iter()
        .flat_map(|listed| held_back(state, listed))
        .chain(tools.iter().map(|name| tool_named(name)))
        .collect()
}

/// Have `entries` and `tools`, which the person has just listed for `scope`,
/// wait for a yes given from now on. `source` is what listed them, which the
/// record of each answer forgotten says.
///
/// A yes for one topic, or for a conversation or a schedule in one, stands
/// where another topic's list changed; a yes that reaches past the scope is
/// forgotten whole, since nothing says of a part of it that it is over.
pub(crate) async fn put_on_the_list(
    state: &AppState,
    scope: &SettingsScope,
    entries: Vec<WaitsForYes>,
    tools: Vec<String>,
    source: &str,
) -> Result<(), ApiError> {
    if entries.is_empty() && tools.is_empty() {
        return Ok(());
    }
    let listed = things(state, &entries, &tools);
    {
        let mut meanwhile = (state.listed_meanwhile.0)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        meanwhile.push(Listing {
            scope: scope.clone(),
            entries,
            tools,
            at: Instant::now(),
            off_again: Default::default(),
        });
    }
    state.sandbox_grants.changed();
    let unread = |error: swage_core::StorageError| ApiError::internal(error.to_string());
    for stored in (state.storage.every_remembered_answer().await).map_err(unread)? {
        if !listed
            .iter()
            .any(|thing| opens(&stored.answer.subject, thing))
            || !reaches_into(state, &stored.answer, scope).await
        {
            continue;
        }
        let forgotten = state
            .storage
            .forget_answer(stored.id, source, None)
            .await
            .map_err(unread)?;
        if let Some(answer) = forgotten {
            crate::question::close_what_it_opened(state, answer).await;
        }
    }
    // A yes for one time, given while nothing waited on it, is no remembered
    // answer. It waits on its question for the work to take it up, which may
    // have it by now and give it back.
    let mut single = Vec::new();
    for question in (state.storage.answers_not_ended().await).map_err(unread)? {
        if (question.allows().iter())
            .any(|allowed| listed.iter().any(|thing| opens(allowed, thing)))
            && is_asked_within(state, question.session_id, scope).await
        {
            single.push(question.id);
        }
    }
    if !single.is_empty() {
        (state.storage.end_answers(single).await).map_err(unread)?;
    }
    // A site can be open by a page the person handed back, with no answer
    // kept about it.
    if let Some(browser) = state.browser_runtime.host().await {
        let sites: Vec<Resource> = listed
            .into_iter()
            .filter(|thing| matches!(thing.item, ResourceItem::Site { .. }))
            .collect();
        browser.forget_sites_among(&sites);
    }
    Ok(())
}

/// Have `entries` and `tools`, which the person has just taken off the list
/// for `scope`, wait no longer in the turns that began before they were
/// listed there or as they were.
pub(crate) fn take_off_the_list(
    state: &AppState,
    scope: &SettingsScope,
    entries: &[WaitsForYes],
    tools: &[String],
) {
    if entries.is_empty() && tools.is_empty() {
        return;
    }
    {
        let mut meanwhile = (state.listed_meanwhile.0)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for listing in meanwhile
            .iter_mut()
            .filter(|listing| listing.scope == *scope)
        {
            listing.off_again.0.extend_from_slice(entries);
            listing.off_again.1.extend_from_slice(tools);
        }
    }
    state.sandbox_grants.changed();
}

/// Whether a yes to `subject` opens `thing` or a part of it.
fn opens(subject: &QuestionSubject, thing: &Resource) -> bool {
    match (subject, &thing.item) {
        (
            QuestionSubject::ToolCall { tool, .. } | QuestionSubject::ToolVersion { tool, .. },
            ResourceItem::Tool { name },
        ) => tool == name,
        (QuestionSubject::Unsandboxed, ResourceItem::Unconfined) => true,
        _ => subject.resource().is_some_and(|allowed| {
            thing.covers(&allowed)
                || (swage_tool::run_access::service_among(thing, &allowed).is_some()
                    && matches!(allowed.item, ResourceItem::LocalService { .. }))
        }),
    }
}

async fn reaches_into(state: &AppState, answer: &RememberedAnswer, scope: &SettingsScope) -> bool {
    let (SettingsScope::Topic { topic_id }
    | SettingsScope::Agent {
        topic_id: Some(topic_id),
        ..
    }) = scope
    else {
        return true;
    };
    match &answer.remembered_for {
        RememberedFor::Topic { topic_id: of } => of == topic_id,
        RememberedFor::Session { session_id } => {
            is_asked_within(state, Some(*session_id), scope).await
        }
        RememberedFor::Schedule { schedule_id } => {
            match state.storage.get_schedule(*schedule_id).await {
                Ok(Some(schedule)) => crate::question::for_schedule::topic_of(state, &schedule)
                    .await
                    .map_or(true, |of| of == *topic_id),
                // One that cannot be read is taken to run in the topic.
                _ => true,
            }
        }
        RememberedFor::Task { .. } | RememberedFor::Agent { .. } | RememberedFor::Everywhere => {
            true
        }
    }
}

/// Whether what `session_id` asks for is asked for within `scope`. One that
/// cannot be read is taken to be.
async fn is_asked_within(
    state: &AppState,
    session_id: Option<Uuid>,
    scope: &SettingsScope,
) -> bool {
    let (SettingsScope::Topic { topic_id }
    | SettingsScope::Agent {
        topic_id: Some(topic_id),
        ..
    }) = scope
    else {
        return true;
    };
    let Some(session_id) = session_id else {
        return true;
    };
    !matches!(
        state.storage.get_session(session_id).await,
        Ok(Some(session)) if session.topic_id != *topic_id
    )
}

impl TurnAccess {
    /// What waits for a yes in this turn: what its configuration lists, and
    /// what has been listed since it began.
    pub(super) fn list(&self) -> Vec<WaitsForYes> {
        let mut list = self.config.waits_for_yes.to_vec();
        for listing in self.listed_since() {
            for entry in listing.entries {
                if !listing.off_again.0.contains(&entry) && !list.contains(&entry) {
                    list.push(entry);
                }
            }
        }
        list
    }

    /// The tools the person listed since the turn began.
    pub(super) fn tools_listed_since(&self) -> Vec<String> {
        self.listed_since()
            .into_iter()
            .flat_map(|listing| {
                let off = listing.off_again.1;
                (listing.tools.into_iter()).filter(move |tool| !off.contains(tool))
            })
            .collect()
    }

    /// Whether the turn's hold on `resource`, had at `at`, was ended by the
    /// person's listing it since.
    pub(super) fn listed_after(&self, resource: &Resource, at: Instant) -> bool {
        self.listed_since()
            .iter()
            .filter(|listing| listing.at > at)
            .flat_map(|listing| listing.things(&self.state))
            .any(|thing| {
                thing.covers(resource)
                    || swage_tool::run_access::service_among(&thing, resource).is_some()
            })
    }

    fn listed_since(&self) -> Vec<Listing> {
        let meanwhile = (self.state.listed_meanwhile.0)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        meanwhile
            .iter()
            .filter(|listing| {
                listing.at + STARTING > self.taken.began
                    && listing.reaches(self.topic_id, &self.agent_config.agent_id)
            })
            .cloned()
            .collect()
    }
}
