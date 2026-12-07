# Tool design

What a tool takes, returns, fails with and may be called by. The text the
model reads is covered in `description-writing.md`.

## One tool or several

Each extra tool is one more candidate the model has to tell apart, and each
extra mode on a tool is one more way to fill in its arguments wrongly. Choose
by which mistake is the likelier.

One tool with an `action` or `kind` parameter suits operations that share
their caller, their permissions and their return shape, and differ only in
the verb or the kind of thing acted on. Separate tools suit operations whose
required fields differ, whose side effects differ in kind (one reads, one
writes, one spends money), or whose permissions differ, since a permission
entry names a tool and cannot name one mode of it.

## Names

Built-in names are snake_case, the resource first and the action after it
(`file_read`, `file_write`, `web_search`), so that tools on one resource
share a prefix. Follow that. A bare verb gives the model nothing to choose
by, and a name that suggests one action while the description states another
costs trust in both. A name the model sees should say what the tool does and
not which component implements it.

## Parameters

`Tool::parameters()` returns a JSON Schema object, and dispatch validates
every call against the whole of it before `execute` runs
(`crates/swage-tool/src/validation.rs`): required fields, types, `enum`,
bounds, `additionalProperties` and the rest. So:

- State a constraint in the schema and `execute` need not check it again. A
  closed set of values is an `enum`; an object that takes no other keys says
  `additionalProperties: false`.
- A check the schema cannot express goes in `validate_call`, which runs
  before any work and must do no I/O, or in `execute` ahead of the work.
  Either returns `ToolError::InvalidParameters` with a message that says what
  to change, and the call is told as refused: it did not run.
- An argument that can only be judged against what the work finds, as an
  offset is judged against the length of the result it indexes, is rejected
  after the work, and that is a different report: *Whether the work ran*
  below.
- A schema that is not valid JSON Schema fails every call to the tool.
- A provider adapter may send the model a reduced form of the schema, so a
  constraint the model must respect is also stated in that parameter's
  description.
- Where one argument names an action and an action never reads some of the
  other arguments, a model may still send them. The tool can discard them
  from a call of that action by overriding `normalise_call`
  (`crates/swage-tool/src/normalisation.rs`): dispatch then checks, asks
  approval of and runs the call without them, and the call's record keeps
  what the model sent. It only discards. A value the action reads is
  validated as sent, and an argument the tool does not declare is still
  refused.

Name a parameter for exactly what it holds, so that a label cannot be passed
where an identifier is wanted. List the required parameters in `required`.

## Return value

`execute` returns `Result<Value, ToolError>`, and the `Value` is what the
agent acts on next. The framework adds timing and cost around it.

- Return what the agent's next step needs and leave out bookkeeping.
- Return an identifier the model can recognise. Where the real identifier is
  opaque, return it with a readable label beside it.
- Tools that do parallel things return parallel shapes.
- Say what the call changed: the path written, the record created, what is
  now visible to the person.
- Dispatch scans the serialised return value for credential-shaped strings
  and redacts them before the model sees it, so a return shape cannot depend
  on such a string arriving intact.

## Errors

A `ToolError` goes back to the agent's turn loop, which decides whether to
retry, try another tool or report the failure. An error says two things:
what went wrong, which is its variant, and whether the tool's work ran, which
is how the tool marks it.

### What went wrong

- **`InvalidParameters { name, message }`**: the arguments were wrong. It is
  permanent for this call, so `message` says what was wrong and what to pass.
- **`ExecutionFailed { name, message }`**: the arguments were acceptable and
  the call failed all the same: the tool could not start the work, the work
  failed, or it was cut off. This and `Timeout` are the two variants
  `is_retriable()` returns true for, so say in `message` whether a retry
  could succeed.
- **`Timeout { name, duration }`**: the call ran past its limit.
- **`NotFound`** and **`PermissionDenied`** come from the framework. A tool
  does not return them for its own purposes.
- **`RequiresApproval`**, **`RequiresLocationApproval`** and
  **`RequiresDelegation`** are control flow, not failures. The turn loop
  intercepts them to run an approval or a delegation. A tool returns one only
  when it means to start that mechanism, as the delegate tool does with
  `RequiresDelegation`.

A result that arrived intact and reports that the work failed, as a shell
command's non-zero exit does, is not an error. `execute` returns it as `Ok`,
and the tool's `execution_outcome` classifies the value as failed.

### Whether the work ran

A failed call is recorded, shown to the person and reported to the model as
one of three things, and each leads somewhere different. A refused call can
be corrected and sent again freely. A confirmed failure is an answer to act
on. A call that may have run has to be checked before it is repeated, and a
model told so is slow to repeat it. So a wrong report costs something either
way: "may have run" stalls the agent over a call that never started, and
"did not run" invites it to repeat a change that happened.

The tool's work is the operation the caller asked for: the read, the
request, the write, the program. A tool that has only looked at its
arguments, its configuration or state it already holds has not started it.

- **Refused before the work.** Nothing was started. Return
  `InvalidParameters` as it is, and any other error with
  `.before_execution()`: search that is not configured, a host that cannot
  run the program, a browser session the turn does not have. The person is
  told the call was refused and did not run, and the model reads the error
  alone.
- **Failed or rejected after the work.** The work was attempted and the tool
  has its answer. Return the error with `.after_execution()`: a file that
  was not there to open, a service that answered with a refusal, a program
  that raised, an offset beyond the result it indexes. The person is told the
  call failed. The model reads the error alone, and where the error is a
  rejected argument it first reads that the operation ran before its result
  was rejected.
- **Completion unconfirmed.** The work was started and the tool cannot say
  how it ended: a request that got no answer, a worker that died, a time
  limit that ran out. Return `ExecutionFailed` or `Timeout` as it is. The
  person is told completion is unconfirmed, and the model reads, ahead of
  the error, that the operation may have run.

One tool often returns all three. A tool that sends a request to a
configured service, as `web_search` does:

```rust
// Refused: decided from configuration, before any request is sent.
let config = self.provider_config.as_ref().ok_or_else(|| {
    ToolError::ExecutionFailed {
        name: self.name().to_owned(),
        message: "Web search is not configured.".to_owned(),
    }
    .before_execution()
})?;

// Unconfirmed: the request was sent and no answer came back.
let response = request.send().await.map_err(|error| {
    ToolError::ExecutionFailed {
        name: self.name().to_owned(),
        message: format!("Failed to reach search provider: {error}"),
    }
})?;

// Confirmed: the provider answered, and its answer was a refusal.
if !response.status().is_success() {
    return Err(ToolError::ExecutionFailed {
        name: self.name().to_owned(),
        message: format!("Provider returned HTTP {}", response.status()),
    }
    .after_execution());
}
```

Mark every error where the tool knows whether its work ran, and leave one
unmarked only when it cannot tell. An unmarked `InvalidParameters` always says
nothing ran, and an unmarked `ExecutionFailed` or `Timeout` always says the
work may have run, so neither is a neutral default.

- A tool that changes something makes every check it can before the first
  change. A failure or rejection it meets after a change is marked
  `.after_execution()`, and its message says what was changed, because the
  caller will otherwise repeat a change that already happened.
- Where completion is unconfirmed and there is a way to find out, say in the
  message what to check before repeating the call.
- A rejection of the arguments that arrives without saying whether the work
  ran is wrapped by hand, as `ToolError::ExecutionUncertain { source:
  Box::new(error) }`. `.execution_uncertain()` leaves a parameter rejection
  as a refusal, and that would say nothing ran.
- The marking is part of the typed error, and the sandbox channel returns a
  tool's error as text. Every failure of a tool that runs in the sandbox
  child is therefore told as unconfirmed, so a tool whose failures have to be
  told as refused or as confirmed returns true from
  `requires_device_execution()` (the skill's *Wiring a tool*).

Dispatch does the same for its own refusals: a call it stops at permission,
rate limit, schema validation, `validate_call` or a hook's veto is told as
refused. What `execute` returns it passes on as marked, and the unmarked
defaults above are its doing. `ToolError::execution()`
(`crates/swage-core/src/error.rs`) is where an error becomes the record of
the call, and `format_tool_error_for_model`
(`crates/swage-agent/src/agent.rs`) is where it becomes the sentence the
model reads.

### The message

An error message is read by the model. Name what was wrong and how to fix
the call, and leave out stack traces. The model is given the message's first
line, shortened to a limit (`compact_tool_error_detail`, beside
`format_tool_error_for_model`), so what the caller must know goes there.

## Permissions

Which tools an agent may call is its `PermissionConfig`
(`crates/swage-tool/src/permission.rs`), resolved for the agent from the
configuration in force and its definition. `check_permission` decides each
call in this order:

1. A name in **`deny`** is refused, whatever else lists it.
2. The tool must be granted by **`allow`**: by `"*"`, by its own name, or by
   the name of a bundle that contains it. A tool nothing grants is refused.
3. A granted tool that **`require_approval`** lists, by name or through a
   bundle, waits for a person's approval. An entry may carry a timeout and
   what happens when it runs out. Listing a tool there does not grant it.
4. Otherwise the call is allowed.

`bundles` map a label to a list of tool names. A bundle's label can stand
for its tools in `allow` and `require_approval`. `deny` matches tool names
only, so denying a bundle's tools means listing each of them. A tool that
joins an existing family goes into that family's bundle, so that every agent
granted the bundle receives it.

Three things do not grant a tool. A skill's `tools:` front matter records
what the skill expects and authorises nothing. A workflow's or a
delegation's tool list only narrows what the dispatching session already
has. And a tool whose `platform_holder()` names an agent is withheld from
every other agent before permissions are consulted, wildcard included.

For a tool that is dangerous or cannot be undone, decide whether it should
sit behind `require_approval` by default.

## Secrets and where the tool runs

- **`device_secret_keys()`** names the parameter keys that may hold a
  reference to a registered secret. The gateway resolves the reference at the
  host boundary, so the tool receives the secret and the model only ever
  holds the reference. Use it when the tool needs a real credential: the
  tool names the keys and the framework does the resolving.
- **`requires_device_execution()`** returning true keeps the tool in the
  gateway process. The skill's *Wiring a tool* says when a tool must, and
  what a tool that does not must also be added to.

## Changing a tool that exists

Say what its callers rely on before changing it. When tools are merged or
split, each old name is removed everywhere in the same change, and each new
tool's permissions and bundle are decided before it is written. Then go
through *Wiring a tool* for every name that changed.
