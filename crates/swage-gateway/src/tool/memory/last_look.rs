//! What a whole-entry write is held to: the calling session's last look at
//! the reference.
//!
//! `memory_write` replaces everything an entry holds, so it goes through
//! only where the reference stands as the calling session last saw it. A
//! session looks at a reference by reading it with `memory_read`, whether
//! the read finds an entry or finds none, and by writing it whole itself. A
//! session that has not looked is taken to have seen nothing there, so its
//! first write to an empty reference opens an entry and its first write over
//! a recorded one is refused. A refused write is no look: it tells the
//! session that the reference is not as it saw it, never what it holds.
//!
//! Whatever else stands there, by whichever route it came, is [`Unseen`],
//! and the write is refused with the entry left as it stands.
//!
//! The refusals are instruction text: each is all the calling model is told
//! at the moment it has to read again, so edits to them are drafting-tier
//! work.

use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::Mutex;

use crate::memory::{MemoryEntry, MemoryReference};

/// One state of an entry, told from every other by what the entry holds —
/// its summary and its body — so a change by any route, a tool's or a
/// person's editor, counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Revision(u64);

impl Revision {
    pub(crate) fn of(entry: &MemoryEntry) -> Self {
        let mut hasher = std::hash::DefaultHasher::new();
        entry.summary.hash(&mut hasher);
        entry.body.hash(&mut hasher);
        Self(hasher.finish())
    }
}

/// How many looks the gateway keeps. Past this the oldest is forgotten,
/// which can only refuse a write the session must then look again for:
/// a forgotten look counts as no look, never as a look at what stands.
const LOOKS_KEPT: usize = 4096;

/// Each session's last look at each reference, kept while the gateway runs:
/// the revision it saw, or `None` where it found no entry. A session with
/// no look recorded has not looked; a restart forgets every look, and a
/// write then asks for a fresh read.
#[derive(Default)]
pub(crate) struct LastLooks {
    looks: Mutex<KeptLooks>,
}

#[derive(Default)]
struct KeptLooks {
    seen: HashMap<(String, String), Option<Revision>>,
    order: VecDeque<(String, String)>,
}

impl LastLooks {
    /// Record that `session` looked at `reference` and saw `seen`.
    pub(crate) fn record(
        &self,
        session: &str,
        reference: &MemoryReference,
        seen: Option<Revision>,
    ) {
        let key = (session.to_owned(), reference.to_string());
        let mut looks = self
            .looks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if looks.seen.insert(key.clone(), seen).is_none() {
            looks.order.push_back(key);
        }
        while looks.order.len() > LOOKS_KEPT {
            if let Some(oldest) = looks.order.pop_front() {
                looks.seen.remove(&oldest);
            }
        }
    }

    /// What `session` last saw at `reference`; `None` where it found no
    /// entry or has not looked, which a write treats alike.
    pub(crate) fn last_seen(&self, session: &str, reference: &MemoryReference) -> Option<Revision> {
        let looks = self
            .looks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        looks
            .seen
            .get(&(session.to_owned(), reference.to_string()))
            .copied()
            .flatten()
    }
}

/// What stands at a reference that the calling session has not seen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unseen {
    /// An entry is recorded where the session's last look found none, or
    /// where it has not looked.
    Entry,
    /// The entry holds other text than the session last saw in it.
    Change,
    /// The entry the session last saw is gone.
    Deletion,
}

impl Unseen {
    /// What a session whose last look saw `last_seen` has not seen of what
    /// `stands` at the reference now; `None` where the reference stands as
    /// the session saw it, and a write may replace it.
    ///
    /// `R` is whatever tells one state of an entry from another, and `None`
    /// is a reference with no entry: for `last_seen`, a look that found
    /// none or a session that has not looked.
    pub(crate) fn between<R: PartialEq>(last_seen: Option<&R>, stands: Option<&R>) -> Option<Self> {
        match (last_seen, stands) {
            (None, None) => None,
            (None, Some(_)) => Some(Self::Entry),
            (Some(_), None) => Some(Self::Deletion),
            (Some(seen), Some(stands)) if seen == stands => None,
            (Some(_), Some(_)) => Some(Self::Change),
        }
    }

    /// Why the write to `reference` was refused and what the caller does
    /// next, as the calling model reads it: the cause, then the remedy, on
    /// one line with no closing stop. The call's error closes it by saying
    /// that nothing was changed.
    ///
    /// Every remedy starts from a fresh `memory_read`, because only a look
    /// lets the next write through; a write sent again as it was is refused
    /// again.
    pub(crate) fn refusal(self, reference: &MemoryReference) -> String {
        match self {
            Self::Entry => format!(
                "this session has not read the entry now recorded at '{reference}': read it \
                 with memory_read, then write the entry whole from what it holds, with your \
                 own change made to it"
            ),
            Self::Change => format!(
                "the entry at '{reference}' was changed after this session last read it: read \
                 it again with memory_read, then write the entry whole from what it now holds, \
                 with your own change made to it"
            ),
            Self::Deletion => format!(
                "the entry at '{reference}' was deleted after this session last read it: read \
                 it again with memory_read, which will find nothing, then write only what a \
                 new entry should hold, without what the deleted one held"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_write_is_let_through_only_where_the_reference_stands_as_last_seen() {
        let (first, second) = (&"first text", &"second text");
        assert_eq!(Unseen::between::<&str>(None, None), None);
        assert_eq!(Unseen::between(Some(first), Some(first)), None);
        assert_eq!(Unseen::between(None, Some(first)), Some(Unseen::Entry));
        assert_eq!(
            Unseen::between(Some(first), Some(second)),
            Some(Unseen::Change)
        );
        assert_eq!(Unseen::between(Some(first), None), Some(Unseen::Deletion));
    }

    /// The model is shown the first line of an error's detail, up to a
    /// bound, so a refusal that ran past either would lose its remedy.
    #[test]
    fn every_refusal_reaches_the_model_whole_with_its_closing_words() {
        let reference =
            MemoryReference::parse("general/areas/allotment-committee/minutes-and-decisions")
                .unwrap();
        for unseen in [Unseen::Entry, Unseen::Change, Unseen::Deletion] {
            let detail = format!("{}. Nothing was changed.", unseen.refusal(&reference));
            assert!(!detail.contains('\n'), "{detail}");
            assert!(
                detail.chars().count() <= swage_agent::agent::MAX_MODEL_TOOL_ERROR_DETAIL_CHARS,
                "the refusal exceeds the model error-detail bound: {detail}"
            );
            assert!(detail.contains(&reference.to_string()), "{detail}");
            assert!(detail.contains("memory_read"), "{detail}");
        }
    }
}
