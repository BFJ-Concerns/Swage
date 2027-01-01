//! Every installed program polls the same turn-bound sources and records
//! offers before writing to its own transport. Only the program knows
//! when it can do so and what its replies prove.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use futures::{Stream, StreamExt, stream};
use serde_json::Value;
use swage_agent::HostedTurn;
use swage_agent::request_input::{InputOffer, RequestInputs};
use swage_core::{ChatMessage, ContentPart};
use uuid::Uuid;

struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(super) struct Candidate {
    pub offer: InputOffer,
    pub parts: Vec<ContentPart>,
}

pub(super) fn supports(version: &Value, minimum: semver::Version) -> bool {
    version
        .as_str()
        .and_then(|s| semver::Version::parse(s).ok())
        .is_some_and(|v| v >= minimum)
}

/// Poll independently of notifications. A program can be silent for the whole
/// of a long tool call, and admission itself can wait for a hook.
pub(super) fn offers(
    turn: &HostedTurn,
    round: usize,
    previous: HashSet<Uuid>,
) -> impl Stream<Item = Candidate> + '_ {
    let mut ticks = tokio::time::interval(Duration::from_millis(200));
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let earlier = previous.len();
    let sources: Arc<[Arc<dyn RequestInputs>]> = turn.request_inputs().into();
    let execution = *turn.execution();
    let context: Arc<[ChatMessage]> = turn.context().into();
    stream::unfold((ticks, previous), move |(mut ticks, sent)| {
        let sources = Arc::clone(&sources);
        let context = Arc::clone(&context);
        async move {
            ticks.tick().await;
            if turn.is_closing() {
                return None;
            }
            // Poll on a separate task so suspending this stream in a caller's
            // `select!` never leaves a fair storage lock waiter parked behind
            // another lock acquisition on the same task.
            let mut poll = AbortOnDrop(tokio::spawn(async move {
                let mut sent = sent;
                let mut candidates = Vec::new();
                for source in sources.iter() {
                    let Ok(arrivals) = source.pending(&execution, round, &context).await else {
                        tracing::warn!("could not read messages for the running turn");
                        continue;
                    };
                    let mut batch = Vec::new();
                    for arrival in arrivals {
                        let message = arrival.message();
                        if !sent.insert(message.id()) {
                            continue;
                        }
                        let parts = message.content().to_vec();
                        let offer = arrival.offer(&execution, round, sent.len() - earlier - 1);
                        batch.push(Candidate { offer, parts });
                    }
                    if !batch.is_empty() {
                        let offers = batch.iter().map(|c| c.offer.clone()).collect();
                        if source.offered(offers).await.is_ok() {
                            candidates.extend(batch);
                        } else {
                            for candidate in &batch {
                                sent.remove(&candidate.offer.origin.message_id());
                            }
                            tracing::warn!("could not record offers for the running turn");
                        }
                    }
                }
                (candidates, sent)
            }));
            let (candidates, sent) = (&mut poll.0).await.ok()?;
            Some((candidates, (ticks, sent)))
        }
    })
    .flat_map(stream::iter)
}

/// Both stream-json and ACP take text and inline images in order. A
/// reference that cannot be carried must never shed just its picture.
pub(super) fn blocks(
    parts: &[ContentPart],
    image: fn(&str, &str) -> Value,
) -> Result<Vec<Value>, super::Failure> {
    parts
        .iter()
        .filter(|part| !matches!(part, ContentPart::Text{text} if text.is_empty()))
        .map(|part| match part {
            ContentPart::Text { text } => Ok(serde_json::json!({"type":"text","text":text})),
            ContentPart::ImageUrl { url } => {
                let (mime, data) = crate::capabilities::inline_image(url).ok_or_else(|| {
                    super::Failure::Failed("attach the picture as an inline image".into())
                })?;
                Ok(image(mime, data))
            }
        })
        .collect()
}
