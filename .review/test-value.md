---
title: Test Value and Level
relevance: Changes that add or alter automated tests
---
Whether each test is worth keeping and sits at the right level.

A test earns its place when it would catch a real regression in behaviour
someone can observe, and is the cheapest honest way to catch it. A test that
does neither still costs something: it slows the suite, it breaks on
harmless refactors, and it reads as coverage while protecting nothing. This
project would rather have fewer tests that each mean something.

## What good looks like

- The test asserts on observable behaviour or a contract, not on internal
  representation. The shape to match stands up the real store with
  `SqliteStorage::in_memory()`, calls the function, and asserts what a
  caller would see.
- A regression in the thing under test makes the assertion fail, and a
  harmless refactor does not.
- Behaviour that only exists across crate boundaries, such as a turn
  passing from the gateway through the agent to storage and a provider, is
  exercised through the real path in an integration suite under
  `crates/*/tests/`, not imitated with mocks in an isolated unit test.

## What to flag

- A deletion-only test. Its whole purpose is to assert that something no
  longer exists: `is_none()` on a field that was removed, a test named for
  the absence of a removed variant, a guard that a deleted code path stays
  deleted. The compiler and the behavioural tests that remain already
  enforce this. Say what positive behaviour, if any, should be tested in
  its place.
- Fragmented unit tests that should be one integration test. Several
  near-identical tests each rebuild the same scaffolding to assert one
  slice of what is a single end-to-end flow. Where the behaviour only means
  something as the pieces interact, one test through the real path is more
  honest and breaks less often. Name the integration suite that is its
  natural home.
- An over-mocked test. So much is stubbed that the assertion can only
  confirm the test's own setup, and none of the code under test decides
  whether it passes.
- A test that cannot meaningfully fail: a tautological assertion, "it did
  not panic" where a returned value should have been checked, or an
  assertion on a constant the test itself defined.
- A redundant test. It covers exactly what another test already covers and
  would catch no failure the other would miss.

## Out of scope

- Whether the code under test is correct.
- Whether code that has no test should have one.
- How tests are named, formatted or placed in files.
- Flakiness, timing and gaps in the test infrastructure.

## Severity

An over-mocked or tautological test is the serious case, because it
misleads a reader about what is verified. A deletion-only or redundant test
costs upkeep and suite time and nothing more: it sits at the bottom of the
scale unless it hides a real gap in coverage.
