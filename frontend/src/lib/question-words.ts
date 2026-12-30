// What a question to the person is about, and how far an answer to it
// reaches, in the words the page shows: the approval card's answers and the
// list of remembered answers both read them from here.
import type { AnswerScope } from "./protocol/AnswerScope";
import type { QuestionSubject } from "./protocol/QuestionSubject";
import type { RememberedFor } from "./protocol/RememberedFor";
import type { Resource } from "./protocol/Resource";

/** Whom a yes is for, as the person picks it beside the button. */
const REACH: Record<AnswerScope, string> = {
  once: "just this once",
  session: "for this conversation",
  topic: "for this topic",
  schedule: "every time this schedule runs",
  task: "for this task, whoever does it",
  agent: "for this agent, everywhere",
  everywhere: "for every agent, everywhere",
};

export type AnswerUse = "turn" | "resumption" | "action";

/** How long a yes for `scope` to `subject` lasts, or whom it is for. */
export function reachWords(scope: AnswerScope, subject: QuestionSubject, use: AnswerUse = "turn"): string {
  return (scope === "once" ? onceWords(subject, use) : null) ?? REACH[scope];
}

/** What a yes for this once comes to where it is more than one act: a login is
 *  given to the whole command, and a place is open for as long as the agent
 *  works in it (or for the duration of a reply control's action). */
function onceWords(subject: QuestionSubject, use: AnswerUse): string | null {
  const untilDone = {
    action: "for this action",
    turn: "until the agent has finished this turn",
    resumption: "for the turn your answer starts",
  }[use];
  if (subject.kind === "location") return untilDone;
  if (subject.kind !== "resource") return null;
  switch (subject.resource.item.kind) {
    case "login":
      return "for this command";
    case "folder":
    case "site":
    case "local_service":
      return untilDone;
    default:
      return null;
  }
}

/** The two answers to a question about `subject`, and each while it is on
 *  its way. */
export function answerWords(subject: QuestionSubject): Record<"allow" | "allowing" | "deny" | "denying", string> {
  switch (subject.kind) {
    case "keep_change":
      return { allow: "Keep it", allowing: "Keeping…", deny: "Put it back", denying: "Putting it back…" };
    case "unrestricted":
      return { allow: "Switch", allowing: "Switching…", deny: "Don’t switch", denying: "Answering…" };
    case "unsandboxed":
      return { allow: "Run without the sandbox", allowing: "Allowing…", deny: "Don’t run", denying: "Answering…" };
    case "sign_in":
      // Asked for something only the person can do, they go and do it.
      return { allow: "Open the page", allowing: "Opening…", deny: "Not now", denying: "Telling the agent…" };
    default:
      return { allow: "Allow", allowing: "Allowing…", deny: "Don’t allow", denying: "Answering…" };
  }
}

/** What a question about a tool call names: the tool, and where the tool is
 *  asked about one action at a time, the action the answer is for. */
function toolCallWords(subject: Extract<QuestionSubject, { kind: "tool_call" }>): string {
  if (subject.action == null) return subject.tool;
  return subject.action === "" ? `${subject.tool} with no action named` : `${subject.tool} ${subject.action}`;
}

/** Keep literal arguments distinct, including empty ones and paths with spaces. */
function argumentWords(value: string): string {
  return /^[a-zA-Z0-9_./:@%+=,-]+$/.test(value) ? value : JSON.stringify(value);
}

/** The original choice, alongside any wider permissions on offer. */
export function exactWords(subject: QuestionSubject): string {
  if (subject.kind === "resource" && subject.resource.item.kind === "administrator_command") {
    return subject.resource.item.script == null ? "Only this exact command" : "Only this version of the script";
  }
  return subject.kind === "schedule_needs" ? "Only the exact actions listed above" : "Only what was requested";
}

/** What a question about a named thing calls it. */
export function resourceWords({ machine, item }: Resource): string {
  const where = machine == null ? "" : ` on ${machine}`;
  switch (item.kind) {
    case "folder":
      return `${item.access === "write" ? "read and write" : "read"} ${item.path}${where}`;
    case "tool":
      return `run ${item.name}${where}`;
    case "login":
      return `use the login ${item.name}${where}`;
    case "setting":
      return `change ${item.name}${where}`;
    case "site":
      return `contact ${item.host}${where}`;
    case "local_service":
      return `connect to ${item.path}${where}`;
    case "administrator":
      return `run commands as an administrator${where}`;
    case "administrator_command": {
      const target = item.destination == null ? "this computer" : `${argumentWords(item.destination)} over SSH`;
      const login = item.login == null ? "without a stored login" : `with the login “${item.login}”`;
      const on = `on ${target} ${login}`;
      if (item.script == null && !item.command.length) return `run any administrator command ${on}`;
      const action = item.script == null
        ? item.command.map(argumentWords).join(" ")
        : `the script ${argumentWords(item.script)}`;
      const version = item.digest ? ` (script version ${item.digest.slice(0, 12)})` : "";
      const limit = item.script != null || item.digest ? " (only while the script is unchanged)" : "";
      return `run ${action}${version} as an administrator ${on}${limit}`;
    }
    case "unconfined":
      return `run something outside Swage's limits${where}`;
  }
}

export function capitalised(words: string): string {
  return words.charAt(0).toUpperCase() + words.slice(1);
}

/** What a remembered answer allows, in a line of the list. */
export function allowedWords(subject: QuestionSubject): string {
  switch (subject.kind) {
    case "tool_call":
      return `Run ${toolCallWords(subject)}`;
    case "tool_version":
      return `Repeat the same ${subject.tool} call on the same version`;
    case "skill":
      return `Trust ${subject.name} and its scripts (${subject.directory})`;
    case "location":
      return `${subject.access === "write" ? "Read and write" : "Read"} ${subject.path}`;
    case "site":
      return `Contact ${subject.host}`;
    case "secret":
      return `Enter the secret ${subject.name} on ${subject.site}`;
    case "resource":
      return capitalised(resourceWords(subject.resource));
    case "schedule_needs":
      return subject.needs.map((need) => capitalised(resourceWords(need))).join("; ");
    case "keep_change":
      return `Keep ${subject.change}`;
    case "unsandboxed":
      return "Run commands without the sandbox";
    case "sign_in":
      return `Use ${subject.site} yourself when an agent asks`;
    case "unrestricted":
      return "Switch a session to no limits without confirming";
  }
}

/** What a yes for `scope` lets the agent do again, unasked: more than the call
 *  the question shows, and nothing where the yes is for this once. */
export function standingYesWords(subject: QuestionSubject, scope: AnswerScope): string | null {
  if (scope === "once") return null;
  const allows = subject.kind === "tool_call" ? `Run ${toolCallWords(subject)}, whatever it is given` : allowedWords(subject);
  return `Allows, ${reachWords(scope, subject)}: ${allows}`;
}

/** Where a remembered answer applies, in a line of the list. `topicName`,
 *  `sessionName` and `scheduleName` name a topic, a session or a schedule by
 *  its id where the list knows it. */
export function rememberedForWords(
  rememberedFor: RememberedFor,
  topicName: (topicId: string) => string | undefined = () => undefined,
  sessionName: (sessionId: string) => string | undefined = () => undefined,
  scheduleName: (scheduleId: string) => string | undefined = () => undefined,
): string {
  switch (rememberedFor.scope) {
    case "session": {
      const name = sessionName(rememberedFor.session_id);
      return name ? `in the session “${name}”` : `in session ${rememberedFor.session_id}`;
    }
    case "topic": {
      const name = topicName(rememberedFor.topic_id);
      return name ? `in the topic ${name}` : `in topic ${rememberedFor.topic_id}`;
    }
    case "schedule": {
      const name = scheduleName(rememberedFor.schedule_id);
      return name ? `every time the schedule “${name}” runs` : "in the runs of one schedule";
    }
    case "task":
      return `in the task ${rememberedFor.task_id}`;
    case "agent":
      return `for the agent ${rememberedFor.agent_id}`;
    case "everywhere":
      return "everywhere";
  }
}
