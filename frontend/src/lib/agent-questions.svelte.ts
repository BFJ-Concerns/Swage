import type { AgentQuestion } from "./protocol/AgentQuestion";
import { listAgentQuestions } from "./protocol/client";
import { openSharedWorkSurfaceChannel } from "./api/work-surface";
import { questionDraft, writeAnswer } from "./stores/question-drafts";

export function followQuestions(place: () => { session: string; thread: string } | null) {
  let questions = $state<AgentQuestion[]>([]);
  let failed = $state(false);
  let generation = 0;
  // Read apart, so a place named afresh with the same session and thread
  // changes nothing: the cards stay, with whatever is being typed in them.
  const session = $derived(place()?.session);
  const thread = $derived(place()?.thread);

  async function refresh() {
    const request = ++generation;
    if (!session || !thread) return;
    const current = { session, thread };
    try {
      const found = await listAgentQuestions(current.thread);
      if (request !== generation) return;
      questions = found.questions.filter(q => q.session_id === current.session && q.thread_id === current.thread);
      for (const q of questions) {
        if (q.progress.status === "answered" && questionDraft(q.id)) writeAnswer(q.id);
      }
      failed = false;
    } catch {
      if (request === generation) failed = true;
    }
  }

  $effect(() => {
    questions = [];
    failed = false;
    if (!session || !thread) return;
    const current = session;
    void refresh();
    const channel = openSharedWorkSurfaceChannel();
    channel.onSignal(event => {
      if (event.type === "lagged" || (event.type === "session_updated" && event.session_id === current)) void refresh();
    });
    channel.onReconnect(refresh);
    return () => { generation++; channel.close(); };
  });

  return {
    get open() { return questions.filter(q => q.progress.status === "open"); },
    get history() { return questions.filter(q => q.progress.status !== "open"); },
    get failed() { return failed; },
    refresh,
  };
}
