//! Where the person spoke during a turn, shared by conversation views and
//! model history. An input's submission time can precede the work the agent
//! completed before receiving it.

use std::collections::{HashMap, HashSet};

use swage_core::{GatewayError, Role};
use swage_storage::{Message, MessageOrigin, Storage, request_input::ReceivedBy};
use uuid::Uuid;

/// The order the requests carried the inputs in. A program can make several
/// requests in a single round, even without making a call between them.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Place {
    round: usize,
    sequence: usize,
    position: usize,
    after_call: Option<i32>,
}

impl Place {
    /// Does this input follow the given work? A round's opening reasoning
    /// precedes its first call. Nested calls take their outer call's place.
    pub(crate) fn follows(self, round: i32, call: Option<i32>) -> bool {
        let Ok(round) = usize::try_from(round) else {
            return true;
        };
        self.round > round
            || (self.round == round && self.after_call.is_some() && self.after_call >= call)
    }
}

/// Join only to rows in this read. A request can settle between the thread
/// snapshot and the receipt read, and a branch may end part way through it.
pub(crate) async fn places(
    storage: &dyn Storage,
    messages: &[Message],
) -> Result<HashMap<Uuid, (Place, Option<String>)>, GatewayError> {
    let candidates: HashMap<_, _> = messages
        .iter()
        .filter(|message| {
            message.role == Role::User
                && ((message.origin == MessageOrigin::User && !message.delivered)
                    || (message.origin == MessageOrigin::Delegation && message.delivered))
        })
        .filter_map(|message| Some((message.id, message.turn_id?)))
        .collect();
    let mut places = HashMap::new();
    if candidates.is_empty() {
        return Ok(places);
    }
    let turns = candidates.values().copied().collect::<HashSet<_>>();
    let turns: Vec<_> = turns.into_iter().collect();
    for receipt in storage.steering_receipts(&turns).await? {
        let turn = receipt.offer.turn_id;
        let id = receipt.offer.origin.message_id();
        if candidates.get(&id) != Some(&turn) {
            continue;
        }
        let (sequence, after_call, sent_to) = match receipt.request {
            ReceivedBy::SentToProgram {
                program,
                after_call_position,
            } => (0, after_call_position, Some(program)),
            ReceivedBy::Program {
                sequence,
                after_call_position,
                ..
            } => (sequence, after_call_position, None),
            ReceivedBy::Attempt { .. } | ReceivedBy::Generic => (0, None, None),
        };
        places.insert(
            id,
            (
                Place {
                    round: receipt.offer.round,
                    sequence,
                    position: receipt.offer.position,
                    after_call,
                },
                sent_to,
            ),
        );
    }
    Ok(places)
}
