// grounding — blind cross-family codebase grounding for the shedding run's
// beat 2: per candidate feature, one reader investigates the code repo
// to judge whether it is actually BUILT (blind to what anyone expects or
// remembers), then — only for the candidates judged built, the shed direction
// that deletes intent — the OTHER reader independently verifies the claim
// before it is allowed to shed. Returns a cut/keep list; a feature sheds only
// on a positive find AND a cross-family confirm, judged on the two models that
// answered for that feature, so a find and a confirm that did not come from
// models of two known, different families keep it.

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
// Whether a confirm was cross-family is judged on the models that answered.
const setUpToDiffer = Boolean(workerFamily("first") && workerFamily("second")
  && workerFamily("first") !== workerFamily("second"));
if (!setUpToDiffer)
  log("[staffing] the two readers are not set up on models of different families; name one of each in args.models.first and args.models.second for a cross-family confirm, without which nothing sheds");
// What each reader ran on, from the calls that answered, and whether every
// candidate given to a second reader was confirmed or refused by a second
// family: for whoever reads the result. Candidates each reader found alone
// were checked once, whatever the two readers ran on. A shed is decided per
// candidate, below, and not on this.
const staffingReport = (list) => {
  const checked = list.filter((entry) => entry.cross_family !== null);
  return {
    readers: Object.fromEntries(READERS.map((name) => [name, roleWork(name)])),
    cross_family: checked.length ? checked.every((entry) => entry.cross_family) : null,
  };
};

// This is shedding's beat 2 (see references/shedding-workflow.md).
// Workers must read the real code: the repo path arrives as an arg and every
// worker is placed there (cwd). Keep the expected result blind: describe
// the capability in observable terms, never as a claim to confirm.
//
// A feature sheds only when the finder says "built" AND the
// other reader, of a different family, independently confirms it. Anything else — not-built, partial, unknown, a
// finder that produced nothing, a verifier that could not confirm — KEEPS the feature. The
// cross-family verify runs only for the "built" set.
//
// Do not relax that two-positive rule: nothing downstream re-checks it. A false "built"
// sheds a feature that was never built — compressed to a sentence, detail demoted to
// shed/ — and the preservation passes read the relocation as accounted-for, not as a
// loss. A false "not-built" only leaves a feature uncompressed, and self-corrects on the
// next run.
//
// INPUT (pass as the run's args):
//   {
//     "repo": "/abs/path/to/code/repo",          // workers read this; REQUIRED
//     "models": { "first": "…", "second": "…" },  // optional: the model each reader runs on, by catalogue key or alias; name two families for a cross-family run
//     "candidates": [                             // the beat-1 sweep list
//       {
//         "id":      "c1",                         // stable handle for this candidate
//         "feature": "what a user/caller can do, or what the code would contain, in OBSERVABLE terms — NOT 'the README says ...'",
//         "where":   "where it lives in the README (optional, for the main session's own bookkeeping)"
//       }
//     ]
//   }
//
// OUTPUT (the run's result): { repo, readers, cross_family, cut_keep_list[] }. readers gives,
// for each of the two, the model and family that answered its calls (null where more than
// one did, none answered, or the family is not known) and how many of its calls answered;
// cross_family is true only where every candidate that went to a verifier was answered for
// by finder and verifier from two known, different families, and null where none went to
// one. Each entry carries the verdict
// (shed|keep), the finder's build judgement and evidence, the family that answered as
// finder (finder_family) and — for the built set — the
// cross-family verifier's confirmation and evidence, the family that answered as verifier
// (verifier_family) and whether that confirm was cross-family (cross_family; null where no
// verifier ran). The main session sheds the "shed"
// entries, keeps and reports the rest, and surfaces any finder/verifier disagreement to the
// human rather than resolving it silently. The cut_keep_list is also the
// `deliberate_changes.cut_keep_list` input the preservation workflow expects.
//
// An entry may also carry `verifier_out_of_scope_concerns` (null when the verifier had
// none): the verifier's objection to the QUESTION rather than its answer — the candidate
// describes the capability wrongly, or a true/false verdict would mislead either way.
// Read these BEFORE trusting the verdicts beside them, and take them to the human: a
// mis-stated candidate can earn a clean "confirmed built" and shed the wrong thing.

const cfg = args || {};
const repo = (cfg.repo || "").trim();
const candidates = Array.isArray(cfg.candidates) ? cfg.candidates : [];
if (!repo) throw new Error("grounding needs a repo path for the workers to investigate");
if (candidates.length === 0) {
  // An empty sweep is a valid answer — nothing to ground, nothing to shed.
  return { repo, ...staffingReport([]), cut_keep_list: [] };
}

// Load-balance the finders 50/50 so neither reader dominates the fact pool; the verifier is
// always the OTHER one, so a "built" call is never confirmed by its own finder.
const finderFor = (i) => READERS[i % 2];
const other = (reader) => (reader === "first" ? "second" : "first");

// Keep reply schemas an object with additionalProperties:false and every
// property required, with explicit "empty when none" conventions — a worker
// compelled to emit every declared property must have an honest blank
// available, and a null result can then only mean worker collapse.
const findingSchema = {
  type: "object",
  additionalProperties: false,
  required: ["built", "evidence", "files", "observed_vs_inferred"],
  properties: {
    built: { type: "string", enum: ["built", "partial", "not-built", "unknown"] },
    // What was found, with file paths and quoted code — never a bare verdict.
    evidence: { type: "string" },
    files: { type: "array", items: { type: "string" } },
    // Grounding rule made structural: keep what the code shows apart from what you infer.
    observed_vs_inferred: { type: "string" },
  },
};

const verifySchema = {
  type: "object",
  additionalProperties: false,
  required: ["confirmed_built", "reason", "evidence", "out_of_scope_concerns"],
  properties: {
    // True ONLY if the verifier independently finds it genuinely and completely implemented.
    confirmed_built: { type: "boolean" },
    reason: { type: "string" },
    evidence: { type: "string" },
    // Somewhere to say "your question is the wrong one". A verifier that finds the
    // candidate's stated capability mis-described — so that confirming or denying it
    // both mislead — has no way to report that through confirmed_built, and without
    // this field the objection gets folded into hedging about the assigned question
    // and lost. Required with an explicit empty-string convention rather than
    // optional: a schema-bound worker is compelled to emit every declared
    // property, so an optional field would invite invented content instead of
    // an honest blank.
    out_of_scope_concerns: { type: "string" },
  },
};

const findPrompt = (candidate) =>
  `You are investigating a codebase to determine whether a specific capability is actually
implemented. Judge ONLY the code you find — you are blind to what anyone expects, planned, or
remembers, and that is deliberate. Do not assume it is built because it sounds finished.

The code repository to investigate:
${repo}

Read the code there. The capability to check, in observable terms:
${candidate.feature}

Decide which of these the code supports, and report it as \`built\`:
- "built": the capability is genuinely and completely implemented in the code.
- "partial": started or stubbed, but not complete enough to stand as its own documentation.
- "not-built": no implementation found.
- "unknown": you could not determine it from the code available.

Grounding rules — these make the finding usable rather than noise:
- Attach evidence to your verdict: name the files (\`files\`) and quote the code that decides
  it (\`evidence\`). A verdict with no evidence is not a finding.
- Quote the code; do not paraphrase what you think it does.
- "unknown" / "could not verify" is a valid, welcome answer. Do NOT round an uncertain read
  up to "built" — a wrong "built" is the expensive error here.
- Keep what you OBSERVE in the code separate from what you INFER (\`observed_vs_inferred\`).

Reply with a single JSON value conforming to the schema. Reason first if you need to, then give the JSON inside a single \`\`\`json fenced code block — every JSON value in your reply is checked against the schema and the LAST valid one is read, so use exactly one fence and put nothing schema-shaped after it. A reply that is the bare JSON value alone, with no prose at all, also works. Never restate the schema or show a sample answer; the only JSON value in your reply is your actual answer.`;

const verifyPrompt = (candidate, finding) =>
  `You are independently verifying a claim that a codebase capability is FULLY implemented. A
prior investigation, by another worker, concluded it is built. Your job is not to agree —
it is to check for yourself and hunt for why that conclusion is WRONG: is it actually only
partial, stubbed, scaffolded, or absent once you read the code? Confirm it built only if you
independently find it so.

The code repository:
${repo}

The capability claimed built, in observable terms:
${candidate.feature}

What the prior investigation reported (treat as a claim to test, not as truth):
${JSON.stringify({ files: finding.files, evidence: finding.evidence }, null, 2)}

Read the code yourself. Set \`confirmed_built\` true ONLY if you independently find the
capability genuinely and completely implemented; set it false if it is partial, stubbed, or
absent, or if you cannot confirm it from the code. Attach your own evidence — quote the code
and name files — and give your \`reason\`. "Could not confirm" maps to false: when in doubt,
do not confirm, because confirming wrongly is what deletes a real feature from the contract.

If something is wrong with the QUESTION rather than the answer — the capability as described
does not match what the code is organised around, the feature is real but the description
names the wrong thing, or a true/false verdict would mislead whichever way it went — say so
in \`out_of_scope_concerns\`. That field is for what this task did not ask you about; use an
empty string when you have nothing, and never pad it.

Reply with a single JSON value conforming to the schema. Reason first if you need to, then give the JSON inside a single \`\`\`json fenced code block — every JSON value in your reply is checked against the schema and the LAST valid one is read, so use exactly one fence and put nothing schema-shaped after it. A reply that is the bare JSON value alone, with no prose at all, also works. Never restate the schema or show
a sample answer; the only JSON value in your reply is your actual answer.`;

// One pipeline per candidate: find → (conditionally) verify by the other reader. pipeline keeps a
// fast candidate moving to verification while a slow one is still being investigated, and
// items are independent — there is no cross-candidate barrier to wait on.
// Every dispatch records on the run journal whether it continued a held
// worker or re-briefed a fresh one, and why — the choice is this script's,
// made per stage (the shipped set's rule: continue where a later turn
// profits from a worker's accumulated context, re-brief where independence
// is the point or the envelope differs).
const dispatching = (label, mode, reason) => log(`[dispatch] ${label}: ${mode} — ${reason}`);

phase("ground");
const items = candidates.map((c, i) => ({ ...c, i }));
log(`grounding ${items.length} candidate(s) against ${repo}`);

// Each find that went to a verifier, by candidate, for the one that fails.
const unverified = new Map();
const results = await pipeline(
  items,
  // Stage 1 — FIND. Load-balanced across both readers; each candidate found by one.
  (item) => {
    const finder = finderFor(item.i);
    dispatching(`find:${finder}:${item.i}`, "re-briefed", "each candidate is found blind by one reader; a finder sharing another candidate's context would read the code with expectations");
    // Started with a handle, which says which model answered this find.
    const find = agentStart(findPrompt(item), {
      role: finder,
      effort: "medium",
      cwd: repo,
      schema: findingSchema,
      label: `find:${finder}:${item.i}`,
    });
    return find.result.then((finding) => ({ item, finder, finding, found_by: find.answeredBy }));
  },
  // Stage 2 — VERIFY, but only the shed direction. Not-built/partial/unknown keep without
  // spending a second check; "built" is confirmed by the OTHER reader before it sheds.
  (prev, item) => {
    if (!prev || !prev.finding) {
      // Finder collapsed after retries — keep conservatively; never shed on no evidence.
      return {
        item,
        finder: prev ? prev.finder : null,
        finding: null,
        found_by: null,
        verifier: null,
        verification: null,
        verified_by: null,
        confirm_cross_family: null,
        verdict: "keep",
        reason: "finder produced no result; kept (never shed without evidence)",
      };
    }
    const finding = prev.finding;
    if (finding.built !== "built") {
      // The safe verdicts: keep the feature fully elaborated, no second check needed.
      return {
        ...prev,
        verifier: null,
        verification: null,
        verified_by: null,
        confirm_cross_family: null,
        verdict: "keep",
        reason: `finder judged "${finding.built}"`,
      };
    }
    const verifier = other(prev.finder);
    dispatching(`verify:${verifier}:${item.i}`, "re-briefed", "the verifier is the other reader by design and reads the code itself: a finder continuing into its own verification would confirm its own call");
    const verify = agentStart(verifyPrompt(item, finding), {
      role: verifier,
      // An adversarial re-derivation whose "yes" deletes intent from the
      // contract earns the step up from the finders' effort.
      effort: "high",
      cwd: repo,
      schema: verifySchema,
      label: `verify:${verifier}:${item.i}`,
    });
    unverified.set(item.i, { ...prev, verifier });
    return verify.result.then((verification) => {
      // Judged on the two calls behind this one candidate: the model that
      // answered as its finder and the one that answered as its verifier. A
      // reader whose model was changed mid-run is caught here, where the
      // readers' set-up would not show it.
      const crossFamily = familiesDiffer(prev.found_by, verify.answeredBy);
      return {
        ...prev,
        verifier,
        verification,
        verified_by: verify.answeredBy,
        confirm_cross_family: crossFamily,
        // Shed ONLY on a positive find AND a cross-family confirm. Anything else keeps.
        verdict: crossFamily && verification && verification.confirmed_built === true ? "shed" : "keep",
        reason:
          verification == null
            ? "verification inconclusive; kept (built unconfirmed)"
            : verification.confirmed_built
              ? crossFamily
                ? "built (finder) and confirmed built (cross-family verifier)"
                : "built (finder) and confirmed built, but the finder and the verifier did not answer from models of two known, different families; kept (a shed needs a cross-family confirm)"
              : `finder said built, but the verifier did not confirm: ${verification.reason}`,
      };
    });
  },
);

// pipeline() aligns its result array to the input items positionally, so a null
// slot — the whole pipeline stage failed for that candidate, rare since a
// schema agent inside a pipeline slot collapses to null rather than
// rejecting (an unknown option key throws UnknownAgentOptionError) — is
// recovered by index. Keep a failed candidate on the list and flag it so
// the main session knows it went unevaluated.
const cut_keep_list = results.map((slot, i) => {
  // A verifier that failed outright gave no answer, as one that ran out of
  // schema attempts gave none. What the finder found stands beside either.
  const r = slot || (unverified.has(i) && {
    ...unverified.get(i),
    verification: null,
    verified_by: null,
    confirm_cross_family: false,
    verdict: "keep",
    reason: "the verifier failed; kept (built unconfirmed)",
  });
  if (!r) {
    const item = items[i];
    return {
      id: item.id,
      feature: item.feature,
      where: item.where || null,
      verdict: "keep",
      built: "unknown",
      finder: null,
      finder_family: null,
      verifier: null,
      verifier_family: null,
      cross_family: null,
      confirmed_built: null,
      finder_evidence: null,
      finder_files: null,
      verifier_evidence: null,
      verifier_out_of_scope_concerns: null,
      reason: "grounding pipeline failed for this candidate; kept (never shed unevaluated)",
    };
  }
  return {
    id: r.item.id,
    feature: r.item.feature,
    where: r.item.where || null,
    verdict: r.verdict, // "shed" | "keep"
    built: r.finding ? r.finding.built : "unknown",
    finder: r.finder || null,
    finder_family: r.found_by ? r.found_by.family : null,
    verifier: r.verifier || null,
    verifier_family: r.verified_by ? r.verified_by.family : null,
    cross_family: r.confirm_cross_family,
    confirmed_built: r.verification ? r.verification.confirmed_built : null,
    finder_evidence: r.finding ? r.finding.evidence : null,
    finder_files: r.finding ? r.finding.files : null,
    verifier_evidence: r.verification ? r.verification.evidence : null,
    // A verifier's objection to the QUESTION, carried through to the main session:
    // it is read before the verdict beside it is trusted, so it must not be dropped
    // here just because the verdict itself was clean.
    verifier_out_of_scope_concerns:
      r.verification && (r.verification.out_of_scope_concerns || "").trim()
        ? r.verification.out_of_scope_concerns.trim()
        : null,
    reason: r.reason,
  };
});

const shedCount = cut_keep_list.filter((c) => c.verdict === "shed").length;
log(`${shedCount}/${cut_keep_list.length} candidate(s) cleared to shed (built + cross-family confirmed)`);
// Surfaced separately from the verdicts: an objection to the question is exactly
// what a clean-looking shed list would otherwise bury.
const flagged = cut_keep_list.filter((c) => c.verifier_out_of_scope_concerns);
if (flagged.length) {
  log(`${flagged.length} candidate(s) carry a verifier concern about the question itself — read these before acting on the verdicts: ${flagged.map((c) => c.id).join(", ")}`);
}

return { repo, ...staffingReport(cut_keep_list), cut_keep_list };
