//! The commands a script's engine sends the gateway.
//!
//! `ChannelWorkflowHost` is the `WorkflowHost` the engine calls: each call
//! becomes a `HostCommand` on the channel the command loop reads, carrying
//! the sender its reply returns on. Admission decides whether a command is
//! sent, deferred while a park is being attempted, or refused once the run
//! has parked.
