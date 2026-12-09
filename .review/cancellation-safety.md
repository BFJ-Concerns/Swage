---
title: Async Cancellation Safety
relevance: Changes to async Rust code that makes more than one write to shared or persisted state with an await between the writes, or that changes what can drop such code before it finishes: a select! race, a timeout, an abort, a dropped caller or the runtime stopping. A change to how a stop or shutdown is decided or recorded does not engage it on that account alone.
---
Whether async code leaves its shared and persisted state consistent at every
point where its future could be dropped before it finishes.

Cancellation here is the Rust sense: a future stops being polled and is
dropped at whichever `.await` it was suspended on. That happens when it
loses a `tokio::select!`, when a `timeout` or `sleep` fires against it, when
its `JoinHandle` is aborted, when the future awaiting it is itself dropped,
as a request handler is when its client disconnects, and when the runtime
stops with it still running. If that happens partway through writes that
were meant to be indivisible, the state is left half-applied and nothing
reports it. The compiler cannot see that the writes belonged together,
nothing panics, and no test fails unless it was written to force the drop.
The fault appears later and intermittently, as a session, thread and turn
state machine that disagrees with itself, or as a persisted row that nothing
owns.

The presence of `select!`, `timeout` or `abort` is not a finding. The
concern is how writes relate to each other across an await that a drop can
land on.

## What good looks like

- Cancellation is cooperative. Work that must be interruptible carries a
  `CancellationToken` and checks it at a point the author chose, so it stops
  where its writes are whole rather than wherever it was suspended. Where
  the token is raced in a `select!`, the arm it beats is dropped, so that
  arm holds no write it could leave half-done.
- Shutdown signals and then drains. It cancels the tokens and gives each
  task a window to finish its writes before the runtime stops, rather than
  aborting tasks in the middle of them. Whatever is still running when the
  window ends is dropped, so the window narrows the hazard and does not
  remove it.
- A handler awaits and then commits. Where it must change several pieces of
  state, it does its awaiting first and commits in one step: one
  transaction, one atomic swap or one channel send.
- State has a single owner where it can. A task that owns its state, takes
  messages over a channel and mutates synchronously between receives cannot
  be left half-written by a caller that was dropped.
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
3. Something can drop it before it finishes: it is, or is awaited inside,
   a `select!` arm that can lose, a future under a `timeout` or raced
   against a `sleep`, a task that can be aborted, a future whose caller can
   be dropped, or work that can still be running when the runtime stops.
   Code that runs because a cancellation token fired is not at risk for
   that reason; it is at risk only where one of these can drop it.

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
deterministic test that drives it, forces the drop at each await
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
- How the product stops work: a person stopping a turn, shutdown
  interrupting one, which ending a stopped turn is given, or the order in
  which two stops land. That code runs to completion. It falls under this
  concern only where something can drop it part-way.

## Severity

A half-write to a persisted state machine is the gravest case: it corrupts
durable state and outlives the process. A partial write to in-memory state
is gone at the next restart and weighs less. A missing cancellation test on
an operation that otherwise looks sound is a gap and not a demonstrated
fault.

The events that drop futures in this service are everyday ones: a timeout
firing, a client going away, a shutdown, and a person stopping a turn
wherever the stop is raced against work in flight. A path that drops a
future is not a rare one, so do not rate a finding down as unlikely. What
decides the weight is whether the inconsistent state can escape the
operation and what it breaks when it does.
