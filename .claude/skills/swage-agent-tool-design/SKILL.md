---
name: swage-agent-tool-design
description: Helps choose and shape the tools a harness, MCP server or plugin gives its agents. Use when proposing a tool, reviewing what to merge, split or remove, or diagnosing why an agent misses a tool, chooses the wrong one or misuses it.
---

# Designing tools for agents

What would the agent do without this tool? Compare it with the best
alternative the agent can actually use under its permissions. Name the
work saved, the mistake prevented or the narrower access made possible,
and what the agent would lose.

## What the evidence says

- Opus 4.8 and GPT-5.5 scored higher with Bash alone than with typed
  tools alone on [two workplace benchmarks](https://arxiv.org/pdf/2609.11999v1)
  (Tables 1 and 9). Adding typed tools beside Bash raised mean token use
  without a detectable pooled score gain. Neither comparison isolates
  a single command wrapper.
- On [fault diagnosis](https://arxiv.org/pdf/2612.24182v1) (Table II),
  11 of 17 local models located the faulty service significantly more
  often with precomputed rankings than with Python over raw telemetry.
  Here the tool did part of the analysis.
- How many tools to show cuts both ways. In a
  [forced choice study](https://arxiv.org/pdf/2605.24660v2) (Table 1),
  the model picked the right tool every time it was shown alone and 87%
  of the time among five. A list of five still came out ahead overall,
  because the right tool was on it more often.
- Overlapping tools distract agents and leave them confused about which
  to use, [Anthropic reports](https://www.anthropic.com/research/writing-tools-for-agents)
  from building its own. It gives no measurement.

## Design judgements

**Keep or retire.** Leave out a wrapper that merely renames an equally
usable command. Even a single endpoint can earn a tool if it keeps a
credential private, exposes the target for approval, avoids quoting
errors or returns just the evidence the model needs. For a weaker local
model that struggles to write a calculation, consider returning the
computed result with enough evidence to question it.

Before retiring a tool, account for existing callers, grants tied to its
name and work only it supports. Consider loading a rare tool on demand
if the agent can discover it from the problem alone. Few calls may mean
nobody can find it.

**Overlap.** When two tools fit the same request, what fact available
*before the call* tells the agent which to choose? Put that distinction
in their names and descriptions. If only the implementation differs,
choose in code. Drop a duplicate that adds nothing.

**Merge or split.** A difference in format can be a parameter.
Combine steps when the next call is inevitable. Opening a page can
return a snapshot with element references. Reading the current page
still earns a separate call if reopening it would lose a filled form.
Keep submission separate when the snapshot determines whether to submit.

An `action` parameter moves the choice into the arguments. Split when
the modes need incompatible inputs or have very different costs or
risks. A grant by tool name alone cannot allow viewing and withhold
submission inside one tool. A dispatcher that enforces grants per
action can.

## When a call goes wrong

Read the actual turn for the model in trouble. Where did it first go wrong?

- **Missing tool.** Check what survived permissions, filtering and
  discovery. A retrieval miss can look like a bad choice.
- **Wrong tool.** Compare the definitions as delivered, including
  [parameter names and grouping](https://arxiv.org/pdf/2610.14334v1)
  (Table 2). Can the model tell when to use each, what it changes and
  what it returns?
- **Wrong arguments.** Supply known values in code. Distinguish
  `account_id` from `account_name`, encode fixed choices as enums and
  validate combinations before acting.
- **Wrong next move.** Pair readable labels with handles the next call
  accepts. Bound large results and show what's missing and how to get
  it. On failure say what took effect, what's unknown and whether to
  correct an input, retry or check the outcome first. A timeout after
  submission can hide a successful write.

## Probation

**Temporary — sunset 2027-01-24:** this skill shipped new on 2026-12-24.
Include any defect in the skill itself that you encounter or work around
in your session report. After 2027-01-24, tell the user to remove this note.
