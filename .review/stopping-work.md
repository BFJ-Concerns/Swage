---
title: Stopping Work
relevance: Changes that start work on behalf of something that can be stopped, such as a turn, a workflow run or step, a session or a background service, or that change how such work is stopped, interrupted, shut down or switched off, or how its ending is recorded
---
Whether work that is stopped ends completely, ends only what was meant to
end, and is recorded as having ended the way it did.

Work in this service is stopped on purpose, and often: a person stops a
turn, shutdown interrupts what is running, a deadline or limit ends a call,
an unanswered question lapses, a feature is switched off while it is
working. Each stop is carried out by code that runs to completion, and each
can still go wrong in ways that pass every test of the ordinary path. Work
started on the stopped thing's behalf keeps running; the stopped thing
leaves behind something an ordinary ending would have cleared; the stop
reaches something it was not meant for; or the record gives a reason other
than the real one. The person then sees a turn that will not stop, a thread
that refuses new turns, a queue that stalls, or a history that says a turn
failed when they stopped it.

## What good looks like

- A stop reaches everything working on the stopped thing's behalf.
  Whatever was started for it, such as a child or delegated turn, a
  workflow run or step, a tool or device call, a subprocess, a plugin
  handler or queued work, is tied to its stop and ends with it.
- A stop that lands while work is still starting is honoured. Work that is
  queued, being admitted or being launched when the stop arrives does not
  start afterwards, and nothing launched on its behalf is left running.
- A stop ends only its target. It does not carry over to the next item in
  a queue, a sibling, or a later piece of work that reuses the same handle
  or slot.
- A stopped thing ends as an ordinary ending would leave things. It
  releases what it held, lets what waits behind it proceed, settles calls
  still outstanding, and keeps what it had already produced and used, such
  as partial output and reported usage.
- The record says why it ended. A person's stop, a shutdown interruption, a
  failure, a lapse and a limit are distinct outcomes, each attributed to
  what actually caused it. Where two reasons can arrive together, which one
  is recorded is decided on purpose, not left to whichever write lands last.
- Stopped work stays stopped. Retry, recovery, resumption and re-entry do
  not start again something that was stopped on purpose.

## What to flag

- Work started on behalf of a turn, run or session with no tie to that
  owner's stop: a spawned task, a started run, a launched process or a
  dispatched call that would carry on after its owner was stopped.
- A stop path that ends the visible thing but not the work beneath it, or
  that works in some states and not others: not while the work is queued,
  not while it is being admitted, not once it has been handed on.
- A stop that reaches past its target and ends work it was not aimed at.
- A stop that leaves a state an ordinary ending would not: a lock or slot
  still held, a thread still busy, a queue not advanced, an outstanding call
  with no result, a record still marked running, output or usage discarded.
- An ending recorded under the wrong reason or the wrong actor: a person's
  stop recorded as a failure, a shutdown recorded as a person's stop, or a
  later stop overwriting a reason that was already settled.
- A way for stopped work to come back: a retry loop that ignores the stop, a
  recovery pass that resumes it, a scheduler that enters it again.

## Out of scope

- Whether a Rust future dropped at an await leaves its writes half-applied.
  That concerns how a future is dropped, not how the service stops work.
- How a stop is presented to the person: wording, controls and layout.
- Whether something should be stoppable at all, which is a product decision.

## Severity

Work that keeps running after its owner was stopped is the gravest case: it
spends, writes or acts for the person after they asked it to stop. A stop
that leaves the owner unable to carry on, such as a thread that refuses new
turns or a queue that stalls, is serious. An ending recorded under the wrong
reason misleads the person and any audit of the run; it weighs less where
nothing acts on the recorded reason.
