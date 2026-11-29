//! The wake gate: a model's verdict on whether a run's pending events
//! are worth waking its lead for. No pending events is a refusal without a
//! model call, and the verdict is journalled with the events it read.
