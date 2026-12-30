//! Pages the person uses themselves.
//!
//! The browser has no window, so a step that only a person can take, such as
//! a sign-in with a code sent to their phone, is taken through a client of
//! Swage's: it is shown the page ([`PersonPage::view`]) and sends back what
//! they do on it ([`PersonPage::act`]). While they have a conversation's
//! page, its agent's calls on it are turned away, so nothing of the page
//! reaches a model until it is handed back.
//!
//! The person may open any site, a local one included: what an agent may
//! open is asked about, and this is the person. The gateway's own address
//! stays shut to every page of this browser.

mod page;
mod reading;
mod typing;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use reqwest::Url;
use serde_json::json;
use swage_core::ToolError;
use swage_core::secret_masking::mask_record_text;
use swage_protocol::client::browser_page::BrowserPageSummary;
use swage_storage::{NewAuditEvent, Storage};
use swage_tool::question::Gone;
use tokio::sync::watch;
use tracing::{debug, warn};
use uuid::Uuid;

pub(crate) use page::{ClosedPage, Ending, PersonPage};
pub(super) use page::{HiddenOnDocument, Size, keep_fields_drawn_again};
use page::{Leaving, Still, web_address};

use super::session_pages::PageUse;
use super::{
    BrowserHost, BrowserProcess, BrowserTurn, INSTALL_SCOPE, PageSession, current_url,
    destination_of,
};
use crate::tool::browser::hand_over_definition;

/// How long a page waits for an agent's call that is using it to finish, or
/// for the person's own last use of it to end.
const LEND_WAIT: Duration = Duration::from_secs(15);
/// How long a page nobody is looking at is kept: long enough to go and find a
/// code or another device.
const KEPT_UNSEEN: Duration = Duration::from_secs(30 * 60);
/// How long a page handed back stays open for its agent's next call, which
/// sets its own limit.
const KEPT_FOR_AGENT: Duration = Duration::from_secs(5 * 60);

/// The pages the person has open, by the id each was given.
pub(super) type PersonPages = HashMap<Uuid, Arc<PersonPage>>;

/// Why a page could not be shown or used, in words for the person.
#[derive(Debug, thiserror::Error)]
pub(crate) enum PersonPageError {
    #[error("This page is closed.")]
    Closed,
    #[error("The browser stopped, and this page closed with it. Open it again to carry on.")]
    BrowserStopped,
    #[error("The agent has no page open here. Enter an address to open one.")]
    NothingOpen,
    #[error("The agent is busy with this page. Try again in a moment.")]
    AgentBusy,
    #[error("You have only just left this page, and it is still closing. Try again in a moment.")]
    StillClosing,
    #[error("The browser did not start: {0}")]
    NotStarted(String),
    #[error("{0}")]
    Refused(String),
}

impl PersonPageError {
    fn own_address() -> Self {
        Self::Refused("That is Swage's own address, which this browser never opens.".into())
    }

    fn not_started(error: ToolError) -> Self {
        Self::NotStarted(match error {
            ToolError::ExecutionFailed { message, .. } => message,
            error => error.to_string(),
        })
    }
}

impl BrowserHost {
    /// Show the person a page: the one `session_id`'s agent has open, as it
    /// stands, or else a new one at `address`. A page they already have open
    /// for the conversation is that one again, so that they can move to
    /// another device part-way.
    pub(crate) async fn show_to_person(
        &self,
        session_id: Option<Uuid>,
        address: Option<&str>,
    ) -> Result<(Arc<PersonPage>, Taken), PersonPageError> {
        let address = match address {
            Some(address) => {
                let url = web_address(address)?;
                if self.own_port.refusal(&url).await.is_some() {
                    return Err(PersonPageError::own_address());
                }
                Some(url)
            }
            None => None,
        };
        let key = match session_id {
            Some(session_id) => session_id.to_string(),
            None => format!("person-{}", Uuid::new_v4()),
        };
        let (process, slot) = self.slot_for_person(&key, address.is_some()).await?;
        // A second opener must see the first one's page, even if both arrived
        // while the previous handover was ending. Only this slot waits for
        // setup. Closing the previous page needs no opening lock.
        let _opening = slot.opening().await;
        {
            let mut pages = self.with_person.lock().await;
            pages.retain(|_, page| !page.browser_closed());
            if let Some(page) = pages
                .values()
                .find(|page| session_id.is_some() && page.session_id == session_id)
            {
                return Ok((Arc::clone(page), Taken::Already));
            }
        }
        let until = tokio::time::Instant::now() + LEND_WAIT;
        loop {
            if process.closed.is_cancelled() {
                return Err(PersonPageError::BrowserStopped);
            }
            if let Ok(lent) = slot.try_lend_to_person() {
                let page = self
                    .begin_person_page(session_id, &key, process, slot, lent, address)
                    .await?;
                self.with_person
                    .lock()
                    .await
                    .insert(page.id, Arc::clone(&page));
                return Ok((page, Taken::Now));
            }
            if tokio::time::timeout_at(until, slot.free()).await.is_err() {
                return Err(if *slot.with_person().borrow() {
                    PersonPageError::StillClosing
                } else {
                    PersonPageError::AgentBusy
                });
            }
        }
    }

    /// Give the person the page `lent` from `slot`, or else a new one at
    /// `address`.
    async fn begin_person_page(
        &self,
        session_id: Option<Uuid>,
        key: &str,
        process: Arc<BrowserProcess>,
        slot: PageUse,
        lent: Option<PageSession>,
        address: Option<Url>,
    ) -> Result<Arc<PersonPage>, PersonPageError> {
        let (session, opens) = match (lent, address) {
            (Some(session), _) => (session, None),
            (None, Some(address)) => match PageSession::open(&process, key, self).await {
                Ok(session) => (session, Some(address)),
                Err(error) => {
                    slot.return_from_person(None, Duration::ZERO).await;
                    return Err(PersonPageError::not_started(error));
                }
            },
            (None, None) => {
                slot.return_from_person(None, Duration::ZERO).await;
                return Err(PersonPageError::NothingOpen);
            }
        };
        let page = PersonPage::begin(
            session_id,
            slot,
            session,
            process,
            self.own_port.clone(),
            self.registered_secrets.current(),
        )
        .await;
        if let Some(address) = opens {
            page.open(address).await;
        }
        Ok(page)
    }

    /// The browser and the slot named `key` in it, both made where `start`
    /// allows it.
    async fn slot_for_person(
        &self,
        key: &str,
        start: bool,
    ) -> Result<(Arc<BrowserProcess>, PageUse), PersonPageError> {
        let mut state = self.lifecycle.lock().await;
        let running = state.processes.current(INSTALL_SCOPE).await;
        if !start {
            return running
                .filter(|process| !process.closed.is_cancelled())
                .zip(state.sessions.running(key))
                .ok_or(PersonPageError::NothingOpen);
        }
        state.forget_ended().await;
        let process = state
            .ensure_process(&self.config, &self.own_port)
            .await
            .map_err(PersonPageError::not_started)?;
        let slot = state.sessions.reserve(key, &process.closed);
        Ok((process, slot))
    }

    pub(crate) async fn person_page(&self, id: Uuid) -> Result<Arc<PersonPage>, PersonPageError> {
        let mut pages = self.with_person.lock().await;
        let page = pages
            .get(&id)
            .map(Arc::clone)
            .ok_or(PersonPageError::Closed)?;
        if page.browser_closed() {
            pages.remove(&id);
            return Err(PersonPageError::BrowserStopped);
        }
        Ok(page)
    }

    /// The pages the person has open, oldest first.
    pub(crate) async fn person_pages(&self) -> Vec<BrowserPageSummary> {
        let mut pages: Vec<_> = self
            .with_person
            .lock()
            .await
            .values()
            .filter(|page| !page.browser_closed())
            .map(|page| page.summary())
            .collect();
        pages.sort_by(|a, b| a.opened_at.cmp(&b.opened_at));
        pages
    }

    /// The person is done with a page. `finished` hands a conversation's page
    /// back to its agent, which may then read the site it is on: they gave it
    /// that page. One that cannot be handed back as it stands stays theirs.
    pub(crate) async fn close_person_page(
        &self,
        id: Uuid,
        finished: bool,
    ) -> Result<ClosedPage, PersonPageError> {
        if !finished {
            return self.end_person_page(id, Leaving::NotFinished, None).await;
        }
        let page = self.person_page(id).await?;
        let still = match page.session_id {
            Some(_) => Some(page.may_be_handed_back().await?),
            None => None,
        };
        self.end_person_page(id, Leaving::Finished, still).await
    }

    async fn end_person_page(
        &self,
        id: Uuid,
        leaving: Leaving,
        still: Option<Still>,
    ) -> Result<ClosedPage, PersonPageError> {
        let page = self
            .with_person
            .lock()
            .await
            .remove(&id)
            .ok_or(PersonPageError::Closed)?;
        let given = |session_id: Uuid, host| self.give_site(&session_id.to_string(), host);
        Ok(page.close(leaving, still, KEPT_FOR_AGENT, given).await)
    }

    /// Close the pages the person left open and has not looked at for
    /// [`KEPT_UNSEEN`]. None goes back to an agent: nobody said it was done.
    pub(crate) async fn close_unseen_pages(&self, now: Instant) -> Vec<ClosedPage> {
        let left: Vec<Uuid> = {
            let mut pages = self.with_person.lock().await;
            pages.retain(|_, page| !page.browser_closed());
            pages
                .values()
                .filter(|page| page.unseen_for(now) >= KEPT_UNSEEN)
                .map(|page| page.id)
                .collect()
        };
        let mut closed = Vec::new();
        for id in left {
            match self.end_person_page(id, Leaving::Unused, None).await {
                Ok(page) => closed.push(page),
                Err(error) => debug!(%error, "a page left open had closed already"),
            }
        }
        closed
    }
}

/// Whether the person was given a page now or had it already.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Taken {
    Now,
    Already,
}

/// The page a call has asked the person to use, kept open while they are
/// asked.
pub(crate) struct AskedPage {
    pub(crate) id: Uuid,
    /// The origin of the page.
    pub(crate) site: String,
    /// The site above is the page's alone when the message has none.
    pub(crate) unknown_message_site: bool,
    /// Whether the person has it now.
    pub(crate) with_person: watch::Receiver<bool>,
    open: PageUse,
}

impl AskedPage {
    /// Ends once the person can no longer hand this page back, with the
    /// reason.
    pub(crate) fn gone(&self) -> Gone {
        Box::pin(self.open.clone().gone(self.id))
    }
}

impl BrowserTurn {
    /// The session's page, for a call that asks the person to use it.
    pub(crate) async fn page_for_person(&self, tool_name: &str) -> Result<AskedPage, ToolError> {
        let refused = |message: &str| ToolError::ExecutionFailed {
            name: tool_name.to_owned(),
            message: message.to_owned(),
        };
        let page = self
            .host
            .lifecycle
            .lock()
            .await
            .sessions
            .existing(&self.session_id)?
            .ok_or_else(|| refused(hand_over_definition::NO_PAGE).before_execution())?;
        let (id, site, unknown_message_site) = page
            .clone()
            .run(self.page_idle, async |slot| {
                let page = slot
                    .as_ref()
                    .ok_or_else(|| refused(hand_over_definition::NO_PAGE))?;
                let open = page.boxes.now();
                let (address, unknown) = match open.as_ref().and_then(|open| open.url.as_ref()) {
                    Some(address) => (address.clone(), false),
                    None => (current_url(&page.page).await?, open.is_some()),
                };
                let mut site = destination_of(&address)
                    .ok_or_else(|| refused(hand_over_definition::NO_PAGE))?
                    .site;
                if mask_record_text(&mut site, &self.page_secrets(page)) {
                    return Err(refused(hand_over_definition::SECRET_ADDRESS));
                }
                Ok((page.id, site, unknown))
            })
            .await
            .map_err(ToolError::before_execution)?;
        Ok(AskedPage {
            id,
            site,
            unknown_message_site,
            with_person: page.with_person(),
            open: page,
        })
    }

    /// The host the session's page is on, where the person handed the
    /// session's agent a page there.
    pub(crate) async fn site_handed_back(&self) -> Option<String> {
        let page = self
            .host
            .lifecycle
            .lock()
            .await
            .sessions
            .running(&self.session_id)?;
        let host = page
            .run(self.page_idle, async |slot| {
                let Some(page) = slot.as_ref() else {
                    return Ok(None);
                };
                Ok(super::host_of(&current_url(&page.page).await?))
            })
            .await
            .ok()
            .flatten()?;
        self.host
            .given_sites(&self.session_id)
            .contains(&host)
            .then_some(host)
    }
}

/// Record that the person took a page, by its site alone: what they do on it
/// is theirs.
pub(crate) async fn record_taken(storage: &dyn Storage, page: &PersonPage) {
    let summary = page.summary();
    record(
        storage,
        summary.session_id,
        summary.id,
        "browser_page_taken",
        format!("the person took {} to use", place(summary.site.as_deref())),
        json!({ "site": summary.site }),
    )
    .await;
}

/// Record that the person is done with a page, and what became of it.
pub(crate) async fn record_closed(storage: &dyn Storage, page: &ClosedPage) {
    let place = place(page.site.as_deref());
    let summary = match page.ending {
        Ending::HandedBack => format!("the person handed {place} back"),
        Ending::Finished => format!("the person finished with {place}, which closed"),
        Ending::NotFinished => format!("the person closed {place} without finishing with it"),
        Ending::LeftUnused => format!("{place} closed after the person left it unused"),
        Ending::NotReturned => {
            format!("the person finished with {place}, which closed: it could not be handed back")
        }
    };
    record(
        storage,
        page.session_id,
        page.id,
        "browser_page_returned",
        summary,
        json!({
            "site": page.site,
            "finished": matches!(
                page.ending,
                Ending::HandedBack | Ending::Finished | Ending::NotReturned
            ),
            "handed_back": page.ending == Ending::HandedBack,
            "agent_pictures_withheld": page.agent_pictures_withheld,
            "left_unused": page.ending == Ending::LeftUnused,
            "open_seconds": page.open_for.as_secs(),
        }),
    )
    .await;
}

fn place(site: Option<&str>) -> String {
    match site {
        Some(site) => format!("a browser page on {site}"),
        None => "a browser page".to_owned(),
    }
}

async fn record(
    storage: &dyn Storage,
    session_id: Option<Uuid>,
    page_id: Uuid,
    event_kind: &str,
    summary: String,
    metadata: serde_json::Value,
) {
    let event = NewAuditEvent {
        id: Uuid::new_v4().to_string(),
        session_id,
        entity_kind: "browser_page".to_owned(),
        entity_id: page_id.to_string(),
        event_kind: event_kind.to_owned(),
        summary,
        metadata,
    };
    if let Err(error) = crate::tool::browser::store_browser_audit(storage, event).await {
        warn!(%error, "failed to record the person's use of a browser page");
    }
}
