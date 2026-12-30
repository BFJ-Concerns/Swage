import type { AgentQuestion } from "./protocol/AgentQuestion";
import { listAgentQuestions } from "./protocol/client";
import { openSharedWorkSurfaceChannel } from "./api/work-surface";
import { questionDraft, writeAnswer } from "./stores/question-drafts";

export function followQuestions(place: () => { session: string; thread: string } | null) {
  let questions = $state<AgentQuestion[]>([]);
  let failed = $state(false);
  let generation = 0;

  async function refresh() {
    const current = place();
    const request = ++generation;
    if (!current) return;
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
    const current = place();
    if (!current) return;
    void refresh();
    const channel = openSharedWorkSurfaceChannel();
    channel.onSignal(event => {
      if (event.type === "lagged" || (event.type === "session_updated" && event.session_id === current.session)) void refresh();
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
