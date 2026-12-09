---
title: Cancellation and Abandonment Safety
relevance: Changes to async Rust code that writes shared or persisted state across an await, or that changes how such work is raced, timed out, cancelled, aborted or shut down
---
Whether async code leaves its shared and persisted state consistent at every
point where its future could be abandoned.

A Rust future can be dropped at any `.await`: when it loses a
`tokio::select!`, when a `timeout` or `sleep` fires against it, when its
`JoinHandle` is aborted, or at shutdown. If that happens partway through
writes that were meant to be indivisible, the state is left half-applied and
nothing reports it. The compiler cannot see that the writes belonged
together, nothing panics, and no test fails unless it was written to force
the cancellation. The fault appears later and intermittently, as a session,
thread and turn state machine that disagrees with itself, or as a persisted
row that nothing owns.

`select!`, `timeout` and `abort` are used correctly throughout this
codebase, so their presence is not a finding. The concern is how writes
relate to each other across an await.

## What good looks like

- Cancellation is cooperative. Long-running work carries a
  `CancellationToken` and checks it at a point the author chose, and the
  cancelled branch leaves storage in a consistent terminal state before it
  returns. The author decides where the future may stop.
- Shutdown signals and then drains. It records the interruption, cancels the
  tokens and gives each task a window to write its own final state. It does
  not abort tasks in the middle of their writes.
- A handler awaits and then commits. Where it must change several pieces of
  state, it does its awaiting first and commits in one step: one
  transaction, one atomic swap or one channel send.
- State has a single owner where it can. A task that owns its state, takes
  messages over a channel and mutates synchronously between receives cannot
  be left half-written by a caller that was dropped. Turn work runs this
  way, as an event stream over a channel.
- Startup recovery is a backstop. It repairs turn state left dangling by an
  unclean exit, and only the state it knows about, so it does not make a
  non-atomic sequence acceptable.

## What to flag

An operation is at risk when three things hold together:

1. It makes more than one write to shared or persisted state: a storage
   write to a record such as a turn, a thread, an approval or a run, a
   channel send that commits a decision, or a write through a shared `Mutex`
   or `RwLock`.
2. An `.await` sits between the first of those writes and the last.
3. It can be abandoned, because it runs inside or is reachable from a
   `select!` arm, a `timeout` or `sleep` race, a task that is aborted, or a
   cancellation or shutdown path.

For an operation at risk, ask whether every combination of state that could
be observed afterwards is still consistent if the future is dropped at each
await between the first write and the last. Flag it when you cannot show
that it is.

The forms it takes in this codebase:

- Two writes that belong together, split by an await. Marking a turn
  terminal and returning its thread to idle as two separately awaited calls
  is the model case: dropped between them, the turn is finished but the
  thread still reads as processing and refuses every later turn.
- A task torn down with `abort()` whose body makes several persisted writes
  across awaits, where nothing reconciles a half-written sequence on the
  next run. Background loops that poll and then write are the usual place.
- An async lock guard held across an await with a mutation on either side.
  Clippy's `await_holding_lock` covers synchronous guards only, so no lint
  reports a `tokio::sync` guard held this way. If the future is dropped
  while the guard is held, the next holder sees a partial write. A short
  critical section with no await in it is fine.

The only reliable evidence that an operation at risk is safe is a
deterministic test that drives it, forces the cancellation at each await
between the writes, and asserts that what is persisted is still consistent.
An operation at risk with no such test is a finding, and a fix that arrives
without one has not been shown to work. The cancellation tests in
`swage-agent` show one way to build such a test: a storage wrapper that
fails one chosen write.

A remedy you suggest should be one of the shapes under *What good looks
like*.

## Out of scope

- Data races, `Send` and `Sync`, and memory safety. The compiler enforces
  these.
- A wrong result that would occur even if the future always ran to
  completion.

## Severity

A half-write to a persisted state machine is the gravest case: it corrupts
durable state and outlives the process. A partial write to in-memory state
is gone at the next restart and weighs less. A missing cancellation test on
an operation that otherwise looks sound is a gap and not a demonstrated
fault.

Shutdown, a timeout and a person stopping a turn are ordinary events for
this service, so an abandonment path is not a rare one. What decides the
weight is whether the inconsistent state can escape the operation and what
it breaks when it does.
