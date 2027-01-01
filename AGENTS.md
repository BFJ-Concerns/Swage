# Agent Notes

## Status

Alpha at version 0.x, with people other than the owner running its releases
and holding data in them. Releases that share a 0.x number form a line. An
upgrade to a later release of the same line, or into the next line, keeps a
data root's stored data and configuration; nothing further back is carried.
A build of main between releases promises nothing, so carrying a data root
forward is owed once for each release and never for each change: change the
stored schema and the formats under a data root freely, and write no
compatibility branch for one change's sake. What a release owes is kept in
one place for each kind of data:

- **The store.** A change to `schema.sql` says what it owes the latest
  release's stores in that release's step, under
  `crates/swage-storage/src/sqlite/release_steps/`, whose module
  documentation says how. Copying rows by table and column name carries most
  changes with nothing added; the step's test fails, naming each difference,
  until the step decides the rest. A change to what a stored value means is
  owed the same way, and `schema.sql` says it too, in the column's name, a
  constraint on it, or a column that holds what the new meaning cannot: a
  store reaches the step by its schema alone, so a conversion under an
  unchanged schema never runs. A step may read the configuration the release
  kept beside its store; it writes nothing there.
- **Configuration.** The files the latest release writes beside the store
  are kept as it wrote them under
  `crates/swage-config/tests/release_data_roots/`, and keep loading.
  `just record-release-data-root <version>` records them as a release is
  cut, and a test fails while the latest release's are missing. A change
  that refuses something a release accepted is named in the changelog as a
  thing to check before upgrading, in an entry under
  `changelog.d/before-upgrading/`.
- **A break.** Data the new form needs that the old store never recorded, or
  has no place for, may be left behind only by the release that opens a new
  line. Say so in your report and in a changelog entry under
  `changelog.d/before-upgrading/`; everything a break does not name is
  carried.

## Build and Verification

Use the repository's `just` targets rather than assembling equivalent command
sequences by hand:

- `just check` for the narrow workspace/frontend type check only.
- `just check-gate` for the fast, pre-test static gate. It runs these stages in
  order and stops at the first failure:
  1. **Tracked-local-state check**
  2. **Tracker-tag check**
  3. **Changelog-entry check** over the entries under `changelog.d/`.
  4. **Documentation-index check** over the generated indexes (`llms-full.txt`
     and the rest, rebuilt with
     `scripts/doc-indexes.sh`).
  5. **Format check**
  6. **Frontend type check**
  7. **Frontend design-token check**
  8. **Clippy** over every Rust target, which is also its Rust type check.
- `just build-dev-embedded` when the gateway needs the current frontend embedded.
- `just test` for the full Rust, frontend, and desktop-smoke suite.
- `just test-e2e` for the browser journeys, which drive the web UI against a
  gateway built from the tree. Neither `just test`, `just verify` nor CI runs
  them; a build run's shakedown runs them once over everything it landed.
  `just test-e2e -g "<journey title>"` runs one journey through the launcher
  that gives it its gateway and environment. Whoever changes a control, a
  sentence or a frame that a journey reads brings the journey along, and shows
  it with `just test-e2e -g`.
- `just test-lib <package> [name...]` for a few of a package's library tests,
  and `just test-integration <package> <target> [name...]` for a few of an
  integration test target's (`integration` in most packages). Use these rather
  than `cargo test -p`, which builds the dependencies again for that package
  alone: these use what the gate, or a run for another package, has built. A
  change to a package others depend on therefore builds the tests of those
  too, as the gate would. Several names run every test that contains one of
  them; `-E '<filterset>'` takes nextest's own filter language, as in
  `just test-lib swage-gateway -E 'test(/first|second/)'`, and chooses within
  the package. A test that hangs is ended after three minutes and named. With
  `SWAGE_TEST_RUNNER=cargo`, for a machine without nextest, the package is
  built alone, `-E` is refused and nothing ends a hung test.
- `just test-repeat <filter> <count>` for a Rust test that fails by chance. It
  runs the whole Rust workspace `<count>` times, for the load a full gate
  makes, with the temporary directory on a disk and then again with it in
  memory. The filter, a regular expression over test names, chooses only which
  tests it reports, as failures over runs on each of the two filesystems, so a
  narrow filter is no quicker. It runs no doctest, frontend or desktop test.
- `just verify` before landing (`just ci` is an alias). It runs these
  stages in order; the last two both run once the first passes:
  1. **Static gate**, which is `just check-gate`.
  2. **Test suite**
  3. **Projection freshness**, that the committed protocol projections are not
     stale.

  CI runs this same recipe, so a green run here means CI's checks passed — a
  new check belongs in `xtask`, not in the workflow file.

- `just check-upgrade` for a change to how a data root is carried forward. It
  builds the latest release from its own source, or the release you name,
  uses a data root made for the purpose under it, and shows what it put there
  being found by a build of the tree.
- `just check-release --hosted <tag or commit>` once a release's commit is made
  and before its tag is pushed. In a fresh checkout of that commit alone it
  runs these in order, stopping at the first failure: the build, the upgrade
  from the release before, and `just verify`. It also pushes the commit to a
  branch under `release-candidate/` on origin, waits for CI to pass on it and
  deletes the branch. `.githooks/check-release-tags` refuses the push of a
  release tag whose own commit has not passed this in the clone, which
  `just assert-release-checked <tag>` also tells.
- `just check-release --quick` before that commit is made: the build and the
  upgrade alone, on the commit that what is staged would be. It refuses a
  checkout with a change not staged. A pass is no pass for the release's own
  commit.

A test that fails by chance — one that passes alone and fails in a full run,
or fails and then passes on retry — is called mended only on the figures
`just test-repeat` gives. Such a test fails by what runs beside it or by where
its temporary directory sits, so a pass alone shows nothing, and neither does
a green gate: the gate retries a failing test twice and reports one that then
passes as flaky without failing the run. Run the recipe on `main` first, at
the commit the mend is cut from, then on the mend with the same filter and
count, and give both results wherever the mend is claimed, as failures over
runs on each filesystem. The run on `main` sets what a clean run of the mend
is worth: where `main` fails seldom, raise the count until it fails several
times, and where it never fails, report that the failure was not reproduced
rather than call the test mended.

To see a change working in the running app, start it with `SWAGE_HOME`
pointing at a fresh directory, so the run never opens or migrates your own
`~/.swage` data, then drive the web UI in a browser or the desktop shell
directly. Keep driving scripts, screenshots and traces outside the repository
rather than adding a project-local driver.

## Working Principles

### Prefer the general path over the special case

Unless it is genuinely unavoidable, don't add a special case where a general
one would serve. When a requirement could be met either by a one-off branch or
by extending a shared path that future work can reuse, extend the shared path.
Special cases multiply — each becomes the template for the next, and the
general capability that would have absorbed all of them never gets built. If a
special case truly is unavoidable, say why at the call site.

### Name model-facing surfaces by function

Anything the model reads should present itself by what it *is* or *does*, not
by the component, codename, or mechanism behind it. This covers labels and
headings (a context section title), the values inside them (a status, a
category), and the framing around them (a tool description, the opening line of
an agent prompt). The model can't distinguish an internal label from genuine
guidance: `## Conversation Summary` says what the block is;
`## Conversation Summary (Structured Extraction)` leaks the mechanism that
produced it and tells the model nothing useful.

Keep internal identifiers — agent ids, struct names, context element keys like
`"prompts"` and `"history"` — in the code, where they address developers. Where
the same concept crosses into the model's context, describe it by function: a
built-in tool's description opens with what the tool does for its caller, and
the assembly element keys stay inside the report and never reach the model.

### Build for experimentation and audit

A core purpose of Swage is to A/B test and record how it works — which
prompt, which tool implementation, which setting produces the better
result. Build for that from the start: when you add or change anything the
system does, ask how it will be recorded and how it could be varied.

Two consequences for new work:

- **Record to one unified, local audit trail.** Whatever a change does — a
  turn, a tool call, an assembly decision, the selection of a variant —
  should be reconstructable afterwards from a single local record, not
  scattered across ad-hoc logs or lost. Everything stays on the machine.
- **Express the choice as a swappable variant, hidden from user and
  model.** Where a behaviour could be done more than one way — a prompt for
  a task, an entire alternative tool implementation, a tunable setting —
  model the alternatives as variants selected per session or per task
  behind a stable surface. The user and the model see the function; neither
  sees which variant is running. This is "Name model-facing surfaces by
  function" applied to experiments: the variant is the mechanism, and the
  mechanism stays hidden.

Experimentation must be switchable off. There has to be a backend plug to
disable it globally and per location — down to a single important task that
shouldn't become anyone's sample. The backend capability is the requirement:
build the seam for it whether or not anything in the UI toggles it.

### The wire contract is one definition, projected

Anything that crosses a process boundary — HTTP request/response bodies,
WebSocket events, device commands — belongs in the `swage-protocol` crate as
plain serde types, defined once. Every consumer is a derived projection: Rust
clients depend on the crate directly; the frontend's TypeScript is generated
from it (ts-rs); the canonical published artifact is the JSON Schema
(schemars), committed to the repo and freshness-checked in CI. If a projection
and the schema ever disagree, the schema wins.

The crate is organised by surface, each emitting its own schema document:
client (conversation, streaming, approvals), hosting/operator, device (duplex
and server-initiated — the server invokes operations on remote execution
clients over a connection the device dialled in, with correlation IDs,
capability advertisement, cancellation, and heartbeats as first-class fields),
and channel (the contract external integrators speak). Subset clients
implement only their surfaces; external parties see only the surface
published to them.

No wire type is hand-authored in the gateway, the clients, or the frontend.
Frontend view types may adapt imports from `frontend/src/lib/protocol/`, but
the wire definition remains in `swage-protocol` and its generated projections.

## Code Review Rules

### Security faults

This settles what a builder protects against as much as what a reviewer
raises. Four things are security faults in Swage, and each is reason to hold a
change back:

1. Someone who is not signed in gets in, or another website acts as the person
   using Swage.
2. An agent gets something that waits for the person's yes without that yes,
   through Swage's own tools, or gets out of the strict setting, under which it
   has only what the person gave it.
3. One of Swage's own parts shows, logs or sends astray a stored secret.
4. Swage says a limit is in force and it is not.

Nothing else is one. Judge anything else as an ordinary bug, by what it does
to a person using Swage. Where it does nothing to them, leave it: build no
protection against it and ask for none.

An agent's limits are there to catch mistakes, because nothing can be reliably
designed to hold an agent determined to get round them. An agent that sets out
to do so, whether of its own accord or because something it read told it to, is
not a fault, and a limit that only such an agent gets past is in force.

This is no leave to remove a protection Swage already has as a side effect of
other work. Nor does it touch the lines in the project's contract (`README.md`
in its annexe) on which cryptographic algorithms Swage chooses: a change that
breaks one is raised as a breach of the contract.
