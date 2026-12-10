import type { WorkspaceState } from "@cortex/workspace-domain";

/** One saved planner note, an eight-answer runtime batch, and a later saved answer. */
export function sprintAnswerOrder(world: WorkspaceState) {
  const sprint = world.sprints[0];
  const session = world.sessions.find(s => s.taskId === sprint.planningTaskId)!;
  const noteAt = new Date(2026, 11, 4, 23, 10).getTime();
  const answeredAt = noteAt + 7 * 60_000;
  sprint.conversation = [{ kind: "note", text: "Coordinator note before the answers", at: noteAt }];
  session.decisions = Array.from({ length: 8 }, (_, i) => ({
    id: `batch-${i}`, kind: "question", from: "", workerId: null, at: noteAt - 60_000, withdrawn: false,
    text: `Planning question ${i + 1}`, options: [], answer: { text: `Batch answer ${i + 1}`, at: answeredAt },
  }));
  session.timeline = session.decisions.map(d => ({ id: d.id, kind: "decision", decisionId: d.id }));
  for (const decision of session.decisions) sprint.conversation.push({ kind: "answer", text: decision.answer!.text, at: answeredAt });
  sprint.conversation.push({ kind: "answer", text: "Later answer", at: answeredAt + 60_000 });
  return world;
}
