//! What has changed of a turn's context report since it was last written.
//!
//! A report gains entries for as long as its turn runs: every model request
//! is one, whole, with what came back. Written as one document, each new
//! request costs the writing of all those before it. So a report is written
//! once, as it was assembled, and from then on by the entries that changed
//! ([`ContextSnapshotStore::update_snapshot`]), which a reader is handed back
//! as the one report ([`ContextSnapshotStore::get_snapshot`]).
//!
//! [`ContextSnapshotStore::update_snapshot`]: crate::ContextSnapshotStore::update_snapshot
//! [`ContextSnapshotStore::get_snapshot`]: crate::ContextSnapshotStore::get_snapshot

use serde_json::Value;

/// A list of the report that grows as the turn goes on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ReportList {
    Attempts,
    Requests,
    Responses,
    Reasoning,
    Compactions,
}

/// The member of the report that holds what was shown to the provider.
pub(crate) const PROVIDER_VISIBLE: &str = "provider_visible";

impl ReportList {
    pub const ALL: [Self; 5] = [
        Self::Attempts,
        Self::Requests,
        Self::Responses,
        Self::Reasoning,
        Self::Compactions,
    ];

    /// The list's field in the object that holds it.
    pub fn field(self) -> &'static str {
        match self {
            Self::Attempts => "provider_attempts",
            Self::Requests => "requests",
            Self::Responses => "responses",
            Self::Reasoning => "reasoning",
            Self::Compactions => "compaction_applied",
        }
    }

    /// Whether the list belongs to what was shown to the provider rather
    /// than to the report itself.
    pub fn is_provider_visible(self) -> bool {
        matches!(self, Self::Requests | Self::Responses | Self::Reasoning)
    }

    pub(crate) fn from_field(field: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|list| list.field() == field)
    }

    /// The list's entries in `report`; none where the report has no such list.
    pub fn entries(self, report: &Value) -> &[Value] {
        let holder = if self.is_provider_visible() {
            &report[PROVIDER_VISIBLE]
        } else {
            report
        };
        holder[self.field()].as_array().map_or(&[], Vec::as_slice)
    }

    /// The list in `report`, made where it is missing. `report` is an object.
    pub fn entries_mut(self, report: &mut Value) -> &mut Vec<Value> {
        let holder = if self.is_provider_visible() {
            let visible = &mut report[PROVIDER_VISIBLE];
            if !visible.is_object() {
                *visible = serde_json::json!({});
            }
            visible
        } else {
            report
        };
        let list = &mut holder[self.field()];
        if !list.is_array() {
            *list = Value::Array(Vec::new());
        }
        list.as_array_mut().expect("just made an array")
    }
}

/// One entry of a list, as it now stands.
#[derive(Debug, Clone, PartialEq)]
pub struct ReportEntry {
    pub list: ReportList,
    /// Its zero-based place in the list.
    pub position: usize,
    pub value: Value,
}

/// The parts of a report that changed. Applied to the report as last
/// written, it gives the report as it now stands.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReportUpdate {
    /// The whole of the report but for the entries the store holds, or is
    /// given here, for its growing lists. `None` where nothing but those
    /// entries changed.
    pub base: Option<Value>,
    /// Entries that are new or changed.
    pub entries: Vec<ReportEntry>,
    /// Lists that have become shorter, with their length.
    pub shortened: Vec<(ReportList, usize)>,
}

impl ReportUpdate {
    pub fn is_empty(&self) -> bool {
        self.base.is_none() && self.entries.is_empty() && self.shortened.is_empty()
    }

    /// Bring `report`, as last written, up to date.
    pub fn apply(self, report: &mut Value) {
        if let Some(mut base) = self.base {
            for list in ReportList::ALL {
                let kept = list.entries(&base).len();
                let earlier = list.entries(report);
                if earlier.len() > kept {
                    let later = earlier[kept..].to_vec();
                    list.entries_mut(&mut base).extend(later);
                }
            }
            *report = base;
        }
        for (list, length) in self.shortened {
            list.entries_mut(report).truncate(length);
        }
        for ReportEntry {
            list,
            position,
            value,
        } in self.entries
        {
            let entries = list.entries_mut(report);
            match entries.get_mut(position) {
                Some(entry) => *entry = value,
                None => entries.push(value),
            }
        }
    }
}
