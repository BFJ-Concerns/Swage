//! What a whole-entry write is held to: the revision of the entry its body
//! was built from.
//!
//! `memory_write` replaces everything an entry holds, and more than one
//! writer changes memory, so a write says which state of the entry it was
//! composed from and goes through only while the entry still stands in that
//! state. The caller carries that state as a [`Revision`]: `memory_read`
//! returns an entry's revision beside its summary and body, a `memory_write`
//! that went through returns the revision of what it left, and a write that
//! replaces an entry gives the one its body was built from. A write that
//! opens an entry gives none.
//!
//! The gateway keeps nothing about what a session has read. It compares the
//! revision a call gave with the entry as it stands, inside the store's
//! change lock (`crate::memory::hold_changes`), so the answer depends on the
//! call and the store alone: a restart loses nothing a later write needs,
//! and a read sent in the same response as a write cannot vouch for it,
//! because the write was composed before that read returned and still
//! carries the older revision.
//!
//! Whatever stands at the reference that the given revision does not account
//! for is [`Unseen`], and the write is refused with the entry left as it
//! stands.
//!
//! The refusals are instruction text: each is all the calling model is told
//! at the moment it has to read again, so edits to them are drafting-tier
//! work.

use serde_json::Value;
use sha2::{Digest, Sha384};

use crate::memory::{MemoryEntry, MemoryReference};

/// One state of an entry, told from every other by what the entry holds —
/// its summary and its body — so a change by any route, a tool's or a
/// person's editor, counts.
///
/// It is the whole SHA-384 of the two in lowercase hex, which is the form
/// the model is given and gives back. Whether a write may replace an entry
/// rests on two revisions being equal, so the digest protects the entry: it
/// is SHA-384, and none of it is cut off to make it shorter to carry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Revision(String);

impl Revision {
    /// The revision of `entry` as the store returned it. Take it from a read
    /// of the store, never from the text a call asked to have written: the
    /// store trims what it records.
    pub(crate) fn of(entry: &MemoryEntry) -> Self {
        let mut digest = Sha384::new();
        // Whether there is a summary, and its length, go in ahead of it, so
        // that no summary and body digest as another pair would: text moved
        // from one to the other, or an absent summary and an empty one.
        match &entry.summary {
            Some(summary) => {
                digest.update([1]);
                digest.update((summary.len() as u64).to_le_bytes());
                digest.update(summary.as_bytes());
            }
            None => digest.update([0]),
        }
        digest.update(entry.body.as_bytes());
        Self(
            digest
                .finalize()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
        )
    }

    /// The revision a call gave in its `revision` argument, or `None` where
    /// it gave none: left out, null or blank all say that the call's body
    /// was built from no entry. Anything else is taken as given, without a
    /// check of its form: a value that is not the standing entry's revision
    /// is refused whatever it is.
    pub(crate) fn given(params: &Value) -> Option<Self> {
        params["revision"]
            .as_str()
            .map(str::trim)
            .filter(|given| !given.is_empty())
            .map(|given| Self(given.to_ascii_lowercase()))
    }

    /// The revision as a tool's result returns it.
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// What stands at a reference that a write's revision does not account for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unseen {
    /// An entry is recorded where the write gave no revision: its body was
    /// built as a new entry's.
    Entry,
    /// The entry holds other text than the write's revision stands for.
    Change,
    /// No entry is recorded where the write gave a revision.
    Deletion,
}

impl Unseen {
    /// What a write whose body was `built_from` one state of a reference has
    /// not seen of what `stands` there now; `None` where the reference
    /// stands as the write took it to, and the write may replace it.
    ///
    /// `R` is whatever tells one state of an entry from another, in the
    /// tools a [`Revision`]. `None` is a reference with no entry: for
    /// `built_from`, a call that gave no revision.
    pub(crate) fn between<R: PartialEq>(
        built_from: Option<&R>,
        stands: Option<&R>,
    ) -> Option<Self> {
        match (built_from, stands) {
            (None, None) => None,
            (None, Some(_)) => Some(Self::Entry),
            (Some(_), None) => Some(Self::Deletion),
            (Some(built_from), Some(stands)) if built_from == stands => None,
            (Some(_), Some(_)) => Some(Self::Change),
        }
    }

    /// Why the write to `reference` was refused and what the caller does
    /// next, as the calling model reads it: the cause, then the remedy, on
    /// one line with no closing stop. The call's error closes it by saying
    /// that nothing was changed.
    ///
    /// A remedy that reads again puts the write in a later response than
    /// the read, because a write sent beside a read was composed without
    /// what the read returns and is refused again. A deleted entry needs no
    /// read: the refusal has already said that nothing stands there.
    pub(crate) fn refusal(self, reference: &MemoryReference) -> String {
        match self {
            Self::Entry => format!(
                "an entry is recorded at '{reference}' and no revision was given: read it \
                 with memory_read, then in a later response write it whole from what that \
                 read returned and your own change, giving that read's revision"
            ),
            Self::Change => format!(
                "the entry at '{reference}' has changed since the revision given: read it \
                 again with memory_read, then in a later response write it whole from what \
                 that read returned and your own change, giving that read's revision"
            ),
            Self::Deletion => format!(
                "the entry at '{reference}' was deleted after the revision given: to open a \
                 new entry there, write again without a revision, with only what the new \
                 entry should hold and nothing the deleted one held"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn entry(summary: Option<&str>, body: &str) -> MemoryEntry {
        MemoryEntry {
            reference: MemoryReference::parse("general/profile").unwrap(),
            summary: summary.map(str::to_owned),
            body: body.to_owned(),
        }
    }

    #[test]
    fn a_revision_stands_for_exactly_one_summary_and_body() {
        let revision = Revision::of(&entry(Some("Who they are."), "Lives in Leeds."));
        assert_eq!(
            revision,
            Revision::of(&entry(Some("Who they are."), "Lives in Leeds."))
        );
        for other in [
            entry(Some("Who they were."), "Lives in Leeds."),
            entry(Some("Who they are."), "Lives in York."),
            entry(Some("Who they are.Lives"), " in Leeds."),
            entry(Some(""), "Who they are.Lives in Leeds."),
            entry(None, "Who they are.Lives in Leeds."),
        ] {
            assert_ne!(revision, Revision::of(&other), "{other:?}");
        }
        assert_ne!(
            Revision::of(&entry(None, "")),
            Revision::of(&entry(Some(""), ""))
        );
        assert_eq!(revision.as_str().len(), 96);
        assert!(
            revision
                .as_str()
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        );
    }

    #[test]
    fn a_call_gives_the_revision_a_result_returned_or_none() {
        let revision = Revision::of(&entry(Some("Who they are."), "Lives in Leeds."));
        assert_eq!(
            Revision::given(&json!({ "revision": revision.as_str() })),
            Some(revision.clone())
        );
        assert_eq!(
            Revision::given(&json!({
                "revision": format!(" {}\n", revision.as_str().to_ascii_uppercase())
            })),
            Some(revision)
        );
        for none in [
            json!({}),
            json!({ "revision": null }),
            json!({ "revision": " " }),
        ] {
            assert_eq!(Revision::given(&none), None, "{none}");
        }
    }

    #[test]
    fn a_write_is_let_through_only_where_the_reference_stands_as_it_was_built_from() {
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
        }
    }
}
