//! Where the person spoke during a turn, shared by conversation views and
//! model history. An input's submission time can precede the work the agent
//! completed before receiving it.

use std::collections::{HashMap, HashSet};

use swage_core::{GatewayError, Role};
use swage_storage::{Message, MessageOrigin, Storage, request_input::ReceivedBy};
use uuid::Uuid;

pub(crate) use swage_storage::request_input::InputPlace as Place;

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
                && message.origin == MessageOrigin::User
                && !message.delivered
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
        let place = receipt.place();
        let sent_to = match receipt.request {
            ReceivedBy::SentToProgram { program, .. } => Some(program),
            _ => None,
        };
        places.insert(id, (place, sent_to));
    }
    Ok(places)
}
