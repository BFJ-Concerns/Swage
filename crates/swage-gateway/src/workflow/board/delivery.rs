//! Plan only a still-waiting worker delivery. A busy worker may pick it
//! up through its inbox. Reconsider what remains on turn settlement and
//! recovery. Only a recorded model request can turn waiting into sent.

use swage_protocol::client::workflow::board::{AddressedTurns, BoardDeliveryReason};

pub enum WorkerAvailability {
    Busy,
    Idle,
    Gone,
}

pub enum WorkerDelivery {
    Wait,
    /// Signal the script once for this worker's waiting batch. Its normal
    /// held-worker send still owns serialisation, limits and approvals.
    Due,
    Missed,
}

impl WorkerAvailability {
    pub fn delivery(self, reason: BoardDeliveryReason, policy: AddressedTurns) -> WorkerDelivery {
        let addressed = matches!(
            reason,
            BoardDeliveryReason::Mention
                | BoardDeliveryReason::Direct
                | BoardDeliveryReason::Question
        );
        match self {
            Self::Gone => WorkerDelivery::Missed,
            Self::Idle if addressed && policy == AddressedTurns::WhenIdle => WorkerDelivery::Due,
            Self::Idle | Self::Busy => WorkerDelivery::Wait,
        }
    }
}
