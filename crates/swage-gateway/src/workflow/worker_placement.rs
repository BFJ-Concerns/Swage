//! The directory a worker runs in, and its authority over it.
//!
//! A placement is a path with the grant that authorises it. It is resolved
//! and journalled before the call it places, provisioned as a worktree where
//! the call asks for isolation, and authorised again from its recorded root
//! on every launch, so a replay acquires no authority the run did not have.
