//! A running turn's context report, and which parts of it the store has yet
//! to be given.
//!
//! The report holds every request the turn's model was sent, each with the
//! conversation so far, so writing all of it for every request would cost a
//! long turn more at each step. Whatever changes the report goes through
//! here, which keeps what changed and writes only that.

mod unfinished;

use std::collections::BTreeSet;

use serde_json::Value;
use swage_core::StorageError;
use swage_storage::{ReportEntry, ReportList, ReportUpdate, Storage};
use uuid::Uuid;

pub(crate) use unfinished::UnfinishedReports;

pub(crate) struct TurnReport {
    report: Value,
    /// How many entries of each list are stored within the report's base,
    /// where they are written again whenever the base is.
    in_base: [usize; ReportList::ALL.len()],
    /// Each list's length as last written.
    written: [usize; ReportList::ALL.len()],
    base_changed: bool,
    changed: BTreeSet<(ReportList, usize)>,
}

/// Write the last of a turn's report. What cannot be written is left for the
/// next start, which masks what there is of the report: the turn has had its
/// ending, and the record of it changes nothing of that.
pub(crate) async fn finish_report(storage: &dyn Storage, turn_id: Uuid, update: ReportUpdate) {
    if let Err(error) = storage.finish_snapshot(turn_id, update).await {
        tracing::warn!(%turn_id, %error, "a turn's context report could not be finished");
    }
}

fn lengths(report: &Value) -> [usize; ReportList::ALL.len()] {
    ReportList::ALL.map(|list| list.entries(report).len())
}

impl TurnReport {
    /// The report as it was assembled, with nothing of it written.
    pub(crate) fn new(mut report: Value) -> Self {
        if !report.is_object() {
            report = serde_json::json!({ "assembly_report": report });
        }
        Self {
            in_base: lengths(&report),
            written: Default::default(),
            base_changed: true,
            changed: BTreeSet::new(),
            report,
        }
    }

    /// The report as it was read from the store, where which of its entries
    /// are stored by themselves is not known.
    pub(crate) fn read_back(report: Value) -> Self {
        let mut read = Self::new(report);
        read.change_all();
        read
    }

    /// The whole report has been written as one document.
    pub(crate) fn stored_whole(&mut self) {
        self.in_base = lengths(&self.report);
        self.settle();
    }

    pub(crate) fn value(&self) -> &Value {
        &self.report
    }

    /// The members of the report besides its growing lists, to change one.
    pub(crate) fn base_mut(&mut self) -> &mut Value {
        self.base_changed = true;
        &mut self.report
    }

    pub(crate) fn entries(&self, list: ReportList) -> &[Value] {
        list.entries(&self.report)
    }

    pub(crate) fn push(&mut self, list: ReportList, entry: Value) {
        let entries = list.entries_mut(&mut self.report);
        entries.push(entry);
        self.changed.insert((list, entries.len() - 1));
    }

    /// Put `entry` in the place of the one at `position`.
    pub(crate) fn replace(&mut self, list: ReportList, position: usize, entry: Value) {
        let earlier = &mut list.entries_mut(&mut self.report)[position];
        if *earlier != entry {
            *earlier = entry;
            self.change_from(list, position, position + 1);
        }
    }

    /// Keep only the entries of `list` that `keep` holds for.
    pub(crate) fn retain(&mut self, list: ReportList, mut keep: impl FnMut(&Value) -> bool) {
        let entries = list.entries_mut(&mut self.report);
        let Some(first) = entries.iter().position(|entry| !keep(entry)) else {
            return;
        };
        entries.retain(keep);
        let length = entries.len();
        self.changed
            .retain(|(changed, position)| *changed != list || *position < length);
        self.change_from(list, first, length);
    }

    fn change_from(&mut self, list: ReportList, start: usize, end: usize) {
        if start < self.in_base[list as usize] {
            self.change_all();
        } else {
            self.changed
                .extend((start..end).map(|position| (list, position)));
        }
    }

    /// Have all of the report written again, each entry by itself.
    fn change_all(&mut self) {
        self.in_base = Default::default();
        self.base_changed = true;
        for list in ReportList::ALL {
            let length = list.entries(&self.report).len();
            self.changed
                .extend((0..length).map(|position| (list, position)));
        }
    }

    fn settle(&mut self) {
        self.written = lengths(&self.report);
        self.base_changed = false;
        self.changed.clear();
    }

    /// Write what has changed since the last write that succeeded.
    ///
    /// Asked for even where nothing has: the store then takes out of what it
    /// holds a value registered as a secret since the last write.
    pub(crate) async fn store(
        &mut self,
        storage: &dyn Storage,
        turn_id: Uuid,
    ) -> Result<(), StorageError> {
        storage.update_snapshot(turn_id, self.update()).await?;
        self.settle();
        Ok(())
    }

    /// The last [`Self::store`], once nothing more can come of the turn.
    pub(crate) async fn finish(self, storage: &dyn Storage, turn_id: Uuid) {
        finish_report(storage, turn_id, self.update()).await;
    }

    /// Whether anything of the report has yet to be written.
    pub(crate) fn has_unwritten(&self) -> bool {
        !self.update().is_empty()
    }

    fn update(&self) -> ReportUpdate {
        ReportUpdate {
            base: self.base_changed.then(|| self.base()),
            entries: self
                .changed
                .iter()
                .map(|&(list, position)| ReportEntry {
                    list,
                    position,
                    value: list.entries(&self.report)[position].clone(),
                })
                .collect(),
            shortened: ReportList::ALL
                .into_iter()
                .map(|list| (list, list.entries(&self.report).len()))
                .filter(|(list, length)| *length < self.written[*list as usize])
                .collect(),
        }
    }

    /// The report with only those entries of its lists that are stored in it.
    fn base(&self) -> Value {
        // Copied member by member, since the lists can hold far more than
        // all the rest.
        let copy = |holder: &Value, visible: bool| {
            let mut copied = serde_json::Map::new();
            for (name, member) in holder.as_object().into_iter().flatten() {
                let list = ReportList::ALL
                    .into_iter()
                    .find(|list| list.is_provider_visible() == visible && list.field() == name)
                    .zip(member.as_array());
                let member = match list {
                    Some((list, entries)) => {
                        Value::from(entries[..self.in_base[list as usize]].to_vec())
                    }
                    None if !visible && name == "provider_visible" => Value::Null,
                    None => member.clone(),
                };
                copied.insert(name.clone(), member);
            }
            Value::Object(copied)
        };
        let mut base = copy(&self.report, false);
        if self.report["provider_visible"].is_object() {
            base["provider_visible"] = copy(&self.report["provider_visible"], true);
        }
        base
    }
}

#[cfg(test)]
mod tests;
