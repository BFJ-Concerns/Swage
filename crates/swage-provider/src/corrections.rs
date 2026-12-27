//! What a server's refusals have taught an adapter about the requests it
//! takes, kept apart from the adapter so that the next one built for the same
//! connection starts with it.
//!
//! An adapter is built afresh often: for each turn of a topic that has its
//! own provider settings, for each check of a model, whenever settings are
//! saved. [`ProviderConfig`](crate::ProviderConfig) therefore carries the
//! [`Corrections`], as a handle. Whoever builds adapters gives every one built
//! for the same connection the same handle
//! ([`with_corrections`](crate::ProviderConfig::with_corrections)); this crate
//! neither names connections nor decides which are the same. An adapter given
//! none learns for itself alone.
//!
//! A further correction is a further field here, read where the request is
//! built and remembered once the server has shown that the corrected request
//! is what it wanted.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError};

/// How requests over one connection depart from the adapter's usual ones.
/// Clones share what is learnt.
#[derive(Debug, Clone, Default)]
pub struct Corrections {
    /// Models that take one system message, at the start, and no other.
    pub(crate) single_system: Refusals,
    /// Models whose requests may not ask for a summary of their reasoning.
    pub(crate) no_summary: Refusals,
}

/// The models that have refused the adapter's usual request in one respect.
/// An adapter can be asked for a model other than its own, and a template
/// belongs to the model even on a server that loads several.
#[derive(Debug, Clone, Default)]
pub(crate) struct Refusals(Arc<Mutex<HashSet<String>>>);

impl Refusals {
    pub(crate) fn contains(&self, model: &str) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(model)
    }

    pub(crate) fn remember(&self, model: &str) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(model.to_owned());
    }
}
