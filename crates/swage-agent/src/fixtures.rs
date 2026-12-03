//! Test-only capture of tracing spans and events.

use std::{
    collections::BTreeMap,
    future::Future,
    sync::{Arc, Mutex, OnceLock},
};

use tracing::{
    Dispatch, Metadata,
    instrument::{WithDispatch, WithSubscriber},
};
use tracing_subscriber::{Registry, layer::SubscriberExt};

#[derive(Clone, Debug)]
pub struct RecordedEvent {
    pub metadata: &'static Metadata<'static>,
    pub fields: BTreeMap<String, String>,
}

impl RecordedEvent {
    pub fn message(&self) -> Option<&str> {
        self.fields
            .get("message")
            .map(String::as_str)
            .filter(|message| !message.is_empty())
    }
}

#[derive(Default)]
struct RecordedTrace {
    spans: Vec<&'static Metadata<'static>>,
    events: Vec<RecordedEvent>,
}

#[derive(Clone, Default)]
pub struct TraceRecorder(Arc<Mutex<RecordedTrace>>);

impl TraceRecorder {
    /// Record on every poll of this future, even if it moves between threads.
    pub fn capture<F: Future>(&self, future: F) -> WithDispatch<F> {
        // With a sole registered dispatcher, tracing can rebuild its shared
        // callsite cache using the rebuilding thread's default. Keep a second
        // dispatcher registered so a thread outside the capture cannot mute it.
        static ANCHOR: OnceLock<Dispatch> = OnceLock::new();
        ANCHOR.get_or_init(|| Dispatch::new(tracing::subscriber::NoSubscriber::default()));

        future.with_subscriber(Registry::default().with(self.clone()))
    }

    pub fn spans(&self) -> Vec<&'static Metadata<'static>> {
        self.0.lock().expect("recorded trace").spans.clone()
    }

    pub fn events(&self) -> Vec<RecordedEvent> {
        self.0.lock().expect("recorded trace").events.clone()
    }

    pub fn messages(&self) -> Vec<RecordedEvent> {
        self.events()
            .into_iter()
            .filter(|event| event.message().is_some())
            .collect()
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for TraceRecorder {
    fn on_new_span(
        &self,
        attributes: &tracing::span::Attributes<'_>,
        _id: &tracing::span::Id,
        _context: tracing_subscriber::layer::Context<'_, S>,
    ) {
        // Metadata retains declared fields whose values are recorded later.
        self.0
            .lock()
            .expect("recorded trace")
            .spans
            .push(attributes.metadata());
    }

    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _context: tracing_subscriber::layer::Context<'_, S>,
    ) {
        #[derive(Default)]
        struct Fields(BTreeMap<String, String>);

        impl tracing::field::Visit for Fields {
            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                self.0.insert(field.name().into(), value.to_owned());
            }

            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0.insert(field.name().into(), format!("{value:?}"));
            }
        }

        let mut fields = Fields::default();
        event.record(&mut fields);
        self.0
            .lock()
            .expect("recorded trace")
            .events
            .push(RecordedEvent {
                metadata: event.metadata(),
                fields: fields.0,
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn records_messages_even_when_another_thread_rebuilds_callsite_interest() {
        let recorder = TraceRecorder::default();
        let log_approval = || tracing::info!(approval_id = "approval-1", "approval settled");
        recorder
            .capture(async {
                tracing::info!(approval_id = "message absent");
                log_approval();
                std::thread::spawn(tracing::callsite::rebuild_interest_cache)
                    .join()
                    .unwrap();
                log_approval();
            })
            .await;
        let events = recorder.messages();
        assert_eq!(events.len(), 2);
        for event in events {
            assert_eq!(event.message(), Some("approval settled"));
            assert_eq!(event.fields["approval_id"], "approval-1");
        }
    }
}
