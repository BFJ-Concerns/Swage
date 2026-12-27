// draft-review — adversarial review of a near-final contract draft, run
// by two readers and SIGHTED on the settled decisions so it
// attacks faithful encoding, internal consistency and genuine gaps rather
// than relitigating decided trade-offs. Returns findings grouped for the main
// session's reconciliation beat: material findings, reopen-prompts for
// challenged decisions, traceability gaps, and a held-findings count.

export const meta = {
  // Each role runs on the model the caller names for it under args.models,
  // and on the model of the conversation that started the run where none is
  // named, or the topic's default model where no conversation started it.
  modelRoles: {
    "first": {"overrideFrom": "/models/first"},
    "second": {"overrideFrom": "/models/second"}
  },
};

const READERS = ["first", "second"];
// Before any reader has run, all that is known is what each is set up on.
// Which models read the draft is reported from the calls that came back, at
// the end of the run.
const setUpToDiffer = Boolean(workerFamily("first") && workerFamily("second")
  && workerFamily("first") !== workerFamily("second"));
if (!setUpToDiffer)
  log("[staffing] the two readers are not set up on models of different families; name one of each in args.models.first and args.models.second for a cross-family review");

// Adversarial reading is priced at high effort on a Claude model and at the
// resting level on any other (references/effort-calibration.md). The effort
// is chosen before the reader runs, so it goes by the model it is set up on.
const readerEffort = (name) => (workerFamily(name) === "claude" ? "high" : "medium");
// Every call a reader makes is named as its role's work, so the run can say
// at its end which models answered for each reader.
const WORKER = Object.fromEntries(
  READERS.map((name) => [name, () => ({ role: name, effort: readerEffort(name) })]),
);

// Run this shortly before the sign-off read, scaled by the size of the change.
//   * Attackers SEE: the full draft, the settled decisions (with their examined/provisional
//     status and rationale), and the change delta.
//   * Attackers do NOT decide anything and do NOT relitigate an EXAMINED decision
//     (one the human and main session actually compared against alternatives — a
//     divergent survey ran, or options were weighed in the conversation). They
//     attack whether the draft faithfully encodes the decisions, whether it is internally
//     consistent, and whether there is a real gap the decisions never addressed. A
//     PROVISIONAL decision (named once, never compared) MAY be challenged — it was never a
//     real choice, so it is not shielded.
//
// The main session metabolises the output with the reconciliation beat (see
// `SKILL.md`): a finding that challenges a settled examined decision
// is surfaced to the human as a reopen question, never applied as a silent reversal.
//
// INPUT (pass as the run's args):
//   {
//     "draft": "the full draft contract (README) text",
//     "settled_decisions": [
//       { "id": "d1", "decision": "...", "status": "examined" | "provisional", "rationale": "..." }
//     ],
//     "delta":  "what THIS session changed (scales how hard to push; '' for greenfield)",
//     "models": { "first": "…", "second": "…" },  // optional: the model each reader runs on, by catalogue key or alias; name two families for a cross-family run
//     "lenses": ["...", ...]   // optional attack lenses; sensible defaults below
//   }
//
// OUTPUT (the run's result): { readers, cross_family, lenses, findings[], reviews[] }. readers
// gives, for each of the two, the model and family that answered its calls (null where
// more than one did, or the family is not known), how many calls it made and how many
// answered, and how many of its attacks came back (attacks_answered of attacks).
// cross_family is true only where both readers' attacks came back through every lens, each
// pair from models of known families that are not the same: an attack that failed read
// nothing, however that reader's other attacks and its merges went. Each raw finding carries the lens and
// reader (`by`) that produced it, with the family of the model that found it, so per-lens
// performance is readable after the run. The main session reads the merged reviews,
// applies the reconciliation beat, and relays material items to the human.

const cfg = args || {};
const draft = cfg.draft || "";
const settled = Array.isArray(cfg.settled_decisions) ? cfg.settled_decisions : [];
const delta = cfg.delta || "";
if (!draft.trim()) throw new Error("draft-review needs a non-empty draft");

const DEFAULT_LENSES = [
  "contradiction & consistency — claims that fight each other, or a clause that contradicts a settled decision's recorded rationale",
  "underspecification — places a downstream builder would have to guess, where the contract should pin the outcome",
  "feasibility & hidden commitment — what this quietly forces to be true, depended-on substrate that is unstated, or success criteria that cannot be verified",
  "traceability — every settled decision should be represented in the draft or explicitly out; flag any that vanished or was silently weakened",
  // The holistic lens: the other four attack clause by clause; this one judges the
  // assembled whole, which no earlier stage reads (the divergent survey widens the
  // table per decision, before the draft exists to be read).
  "shape & proportionality — the draft judged as a whole, with every settled decision taken as fixed: complexity, coupling, or scope that no settled decision or stated constraint actually forces, and any simpler overall shape that would still honour all of them",
];
const lenses =
  Array.isArray(cfg.lenses) && cfg.lenses.length ? cfg.lenses : DEFAULT_LENSES;

const decisionsBlock = settled.length
  ? JSON.stringify(settled, null, 2)
  : "(none recorded yet — treat every load-bearing choice in the draft as still open)";

const findingSchema = {
  type: "object",
  additionalProperties: false,
  required: ["findings"],
  properties: {
    findings: {
      type: "array",
      items: {
        type: "object",
        additionalProperties: false,
        required: [
          "finding",
          "where",
          "category",
          "ledger_relation",
          "severity",
          "evidence",
          "suggested_action",
        ],
        properties: {
          finding: { type: "string" },
          where: { type: "string" },
          category: { type: "string" },
          // How this finding relates to what is already settled — drives the main
          // session's reconciliation beat.
          ledger_relation: {
            type: "string",
            enum: [
              "new",
              "challenges-examined",
              "challenges-provisional",
              "supports",
              "redundant",
            ],
          },
          severity: { type: "string", enum: ["blocker", "material", "minor"] },
          evidence: { type: "string" },
          suggested_action: { type: "string" },
        },
      },
    },
  },
};

// The merge groups findings for the reconciliation beat and enforces log-vs-relay:
// minor/redundant are counted, not dumped on the human.
const mergeSchema = {
  type: "object",
  additionalProperties: false,
  required: [
    "material_findings",
    "reopen_prompts",
    "traceability_gaps",
    "held_findings_count",
  ],
  properties: {
    material_findings: {
      type: "array",
      items: {
        type: "object",
        additionalProperties: false,
        required: ["finding", "where", "category", "severity", "evidence", "suggested_action"],
        properties: {
          finding: { type: "string" },
          where: { type: "string" },
          category: { type: "string" },
          severity: { type: "string", enum: ["blocker", "material"] },
          evidence: { type: "string" },
          suggested_action: { type: "string" },
        },
      },
    },
    // Challenges to settled decisions, framed as QUESTIONS for the human — never
    // applied as reversals. This is the reconciliation contract, made explicit.
    reopen_prompts: {
      type: "array",
      items: {
        type: "object",
        additionalProperties: false,
        required: ["decision_id", "decision_status", "challenge", "new_information"],
        properties: {
          decision_id: { type: "string" },
          decision_status: { type: "string" },
          challenge: { type: "string" },
          // A settled examined decision reopens only on genuinely new information;
          // name it (or say there is none, which means: do not reopen).
          new_information: { type: "string" },
        },
      },
    },
    traceability_gaps: { type: "array", items: { type: "string" } },
    held_findings_count: { type: "integer" },
  },
};

const attackPrompt = (lens) =>
  `You are an adversarial reviewer of a near-final software project contract. Be sceptical,
not agreeable. Attack through this lens: ${lens}

Here is the draft contract:
<draft>
${draft}
</draft>

Here are the decisions the human and author have ALREADY SETTLED this conversation:
${decisionsBlock}
${delta ? `\nWhat changed THIS session (push hardest here):\n${delta}` : ""}

Rules that make your attack useful rather than noise:
- An EXAMINED decision is decided. Do NOT relitigate whether it was the right call. Attack
  whether the draft faithfully ENCODES it, whether anything CONTRADICTS it, and whether it
  left a real GAP. Set ledger_relation="challenges-examined" ONLY if you have concrete new
  information the decision did not account for — otherwise it is not a finding.
- A PROVISIONAL decision was named but never compared against alternatives. You MAY challenge
  it (ledger_relation="challenges-provisional").
- A genuinely new problem the decisions never touched is ledger_relation="new".
- Attach evidence to every finding — quote the draft text. No evidence, no finding.
- "I could not find a problem here" is a valid, welcome result. There is no quota.

Return findings, each tagged with category, ledger_relation, severity, evidence (quoted),
and a concrete suggested_action.

Reply with a single JSON value conforming to the schema. Reason first if you need to, then give the JSON inside a single \`\`\`json fenced code block — every JSON value in your reply is checked against the schema and the LAST valid one is read, so use exactly one fence and put nothing schema-shaped after it. A reply that is the bare JSON value alone, with no prose at all, also works. Never restate the schema or show
a sample answer; the only JSON value in your reply is your actual answer.`;

// Fan-in guard: a reduce worker's prompt is the SUM of the upstream outputs, and one
// worker fed tens of KB degrades to retries, then null. Consolidation composes, so
// tree-reduce — merge size-bounded batches, then merge the batch summaries. At the
// usual finding volume there is one batch and this is a single ordinary merge.
// Measured in string length — a close proxy for bytes on this mostly-ASCII JSON,
// and the bound is a degradation heuristic, not a protocol limit.
const MERGE_INPUT_BOUND = 24_000;
const batchBySize = (items, bytes) => {
  const batches = [[]];
  let size = 0;
  for (const item of items) {
    const len = JSON.stringify(item).length;
    if (size + len > bytes && batches[batches.length - 1].length) {
      batches.push([]);
      size = 0;
    }
    batches[batches.length - 1].push(item);
    size += len;
  }
  return batches;
};

const mergePrompt = (findings) =>
  `You are consolidating adversarial findings on a near-final contract for the main planning
session to act on. You did not write the draft. Several independent reviewers
produced these findings:
${JSON.stringify(findings, null, 2)}

Produce a clean, de-duplicated set the main session can metabolise:
- material_findings: blocker/material findings only, merged so duplicates collapse to one.
- reopen_prompts: every finding that challenges a settled decision, rewritten as a QUESTION
  for the human ("decision d2 settled X because Y — does <new_information> change that?").
  If a challenge to an EXAMINED decision carries no genuine new information, drop it (do not
  manufacture a reopen). Provisional decisions can be questioned freely.
- traceability_gaps: settled decisions not represented in the draft, or silently weakened.
- held_findings_count: how many minor/redundant/supports-only findings you are NOT surfacing
  (they are logged, not dumped on the human).

Do not invent severity to promote a weak finding. Confident noise is still noise.

Reply with a single JSON value conforming to the schema. Reason first if you need to, then give the JSON inside a single \`\`\`json fenced code block — every JSON value in your reply is checked against the schema and the LAST valid one is read, so use exactly one fence and put nothing schema-shaped after it. A reply that is the bare JSON value alone, with no prose at all, also works. Never restate the schema or show
a sample answer; the only JSON value in your reply is your actual answer.`;

// Every lens attacked by BOTH readers, so no lens is seen by only one. No barrier
// before the per-lens attacks; the merge collects them all, then feeds its workers in
// size-bounded batches (see the fan-in guard above) rather than as one raw union.
// Every dispatch records on the run journal whether it continued a held
// worker or re-briefed a fresh one, and why — the choice is this script's,
// made per stage (the shipped set's rule: continue where a later turn
// profits from a worker's accumulated context, re-brief where independence
// is the point or the envelope differs).
const dispatching = (label, mode, reason) => log(`[dispatch] ${label}: ${mode} — ${reason}`);

phase("attack");
const lensRuns = [];
for (let i = 0; i < lenses.length; i++) {
  for (const reader of READERS) {
    lensRuns.push({ lens: lenses[i], reader, i });
  }
}
log(`${lensRuns.length} attacks: ${lenses.length} lens(es) x 2 readers`);

const raw = (
  await parallel(
    lensRuns.map((r) => () => {
      dispatching(`attack:${r.reader}:${r.i}`, "re-briefed", "one fresh attacker per lens and reader: an attacker sharing another lens's context would attack through that lens too, and the per-lens performance the reconciliation reads would blur");
      // Started with a handle, which says which model answered this attack.
      const attack = agentStart(attackPrompt(r.lens), {
        ...WORKER[r.reader](),
        schema: findingSchema,
        label: `attack:${r.reader}:${r.i}`,
      });
      return attack.result.then((res) =>
        (res ? { reader: r.reader, lens: r.lens, answeredBy: attack.answeredBy, ...res } : null));
    }),
  )
).filter(Boolean);
// The models that answered each reader's attacks, through one lens or through
// all of them: the reading the claim of a second family is about.
const attacksAnsweredBy = (reader, lens) =>
  raw.filter((r) => r.reader === reader && (lens === undefined || r.lens === lens))
    .map((r) => r.answeredBy);

// Keep lens attribution alongside reader attribution: the reconciliation beat
// reads per-lens performance (material vs noise), which is impossible to
// reconstruct once findings are flattened.
const allFindings = raw.flatMap((r) =>
  (r.findings || []).map((f) => ({ ...f, lens: r.lens, by: r.reader, family: r.answeredBy.family })),
);
log(`${allFindings.length} raw findings from ${raw.length}/${lensRuns.length} attackers`);

const remergePrompt = (partials) =>
  `You are combining several PARTIAL consolidations of adversarial findings on a contract
draft into one. Each partial already de-duplicated its own batch; your job is the cross-batch
pass: collapse duplicates that landed in different partials, keep the union of everything
else, and sum the held_findings_count values. Do not re-judge severity or invent findings —
consolidate what is here.

The partial consolidations:
${JSON.stringify(partials, null, 2)}

Reply with a single JSON value conforming to the schema. Reason first if you need to, then give the JSON inside a single \`\`\`json fenced code block — every JSON value in your reply is checked against the schema and the LAST valid one is read, so use exactly one fence and put nothing schema-shaped after it. A reply that is the bare JSON value alone, with no prose at all, also works. Never restate the schema or show
a sample answer; the only JSON value in your reply is your actual answer.`;

// Both readers consolidate, so neither curates only its own findings.
// Each reader's merge is a tree-reduce: size-bounded batches of raw findings first, then —
// only when there was more than one batch — a re-merge of the partials, which are far
// smaller than the raw union (deduped, material-only) and safely fit one worker.
phase("merge");
const treeMerge = async (reader) => {
  const batches = batchBySize(allFindings, MERGE_INPUT_BOUND);
  if (batches.length > 1) log(`merge:${reader} tree-reducing in ${batches.length} batches`);
  let level = (
    await parallel(
      batches.map((batch, k) => () => {
        dispatching(`merge:${reader}:${k}`, "re-briefed", "the merge consolidates a given finding set on a fresh worker: an attacker curating its own findings would keep them");
        return agent(mergePrompt(batch), {
          ...WORKER[reader](),
          schema: mergeSchema,
          label: `merge:${reader}:${k}`,
        });
      }),
    )
  ).filter(Boolean);
  // Reduce the partials in bounded rounds too — one giant re-merge would just
  // re-create the ceiling a level up. Deduped partials shrink fast, so this
  // almost always resolves in a single round.
  let round = 0;
  while (level.length > 1) {
    round += 1;
    const groups = batchBySize(level, MERGE_INPUT_BOUND);
    level = (
      await parallel(
        groups.map((group, k) => () => {
          if (group.length === 1) return Promise.resolve(group[0]);
          dispatching(`remerge:${reader}:${round}:${k}`, "re-briefed", "a re-merge combines partials each of which a different worker produced; no single merger holds more than its own batch");
          return agent(remergePrompt(group), {
            ...WORKER[reader](),
            schema: mergeSchema,
            label: `remerge:${reader}:${round}:${k}`,
          });
        }),
      )
    ).filter(Boolean);
    if (level.length === groups.length && groups.length > 1 && groups.every((g) => g.length === 1)) {
      // No group could shrink further (every partial alone exceeds the bound);
      // stop rather than loop — the last level still unions below.
      log(`merge:${reader} tree-reduce stalled at ${level.length} irreducible partials — falling back to mechanical union`);
      break;
    }
  }
  if (level.length === 0) return null;
  if (level.length === 1) return level[0];
  // Irreducible remainder: union mechanically rather than lose findings.
  return {
    material_findings: level.flatMap((p) => p.material_findings || []),
    reopen_prompts: level.flatMap((p) => p.reopen_prompts || []),
    traceability_gaps: level.flatMap((p) => p.traceability_gaps || []),
    held_findings_count: level.reduce((n, p) => n + (p.held_findings_count || 0), 0),
  };
};

const merged = (
  await parallel(
    READERS.map((reader) => () =>
      treeMerge(reader).then((m) => (m ? { reader, ...m } : null)),
    ),
  )
).filter(Boolean);

// What each reader ran on, from the calls that answered, for whoever reads
// the result.
const readers = Object.fromEntries(
  READERS.map((name) => [name, {
    ...roleWork(name),
    attacks: lenses.length,
    attacks_answered: attacksAnsweredBy(name).length,
  }]),
);
const reviews = merged.map(({ reader, ...m }) => ({ reader, family: readers[reader].family, ...m }));
const crossFamily = lenses.length > 0 && lenses.every((lens) =>
  familiesDiffer(attacksAnsweredBy("first", lens), attacksAnsweredBy("second", lens)));
if (!crossFamily)
  log(`[staffing] this review is not one by two model families: attacks came back from ${readers.first.attacks_answered} of ${readers.first.attacks} for the first reader and ${readers.second.attacks_answered} of ${readers.second.attacks} for the second, from the families [${readers.first.families.join(", ")}] and [${readers.second.families.join(", ")}]`);

return { readers, cross_family: crossFamily, lenses, findings: allFindings, reviews };
