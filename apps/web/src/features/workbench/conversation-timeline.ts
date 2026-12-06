import type { AnalysisReportRef, ChatMessage, Event, LoadedOutputRange, OutputProjection, QueryView, Snapshot, SnapshotRefresh } from "../../../../../packages/contracts/generated/boundary.ts";
import { decodeContract } from "../../../../../packages/contracts/validate.ts";

export type ConversationItem =
  | { kind: "message"; key: string; sequence: bigint; message: ChatMessage }
  | { kind: "query"; key: string; sequence: bigint; query: QueryView }
  | { kind: "report"; key: string; sequence: bigint; reference: AnalysisReportRef; conditionChanged: boolean }
  | { kind: "query_notice"; key: string; sequence: bigint; query: QueryView; text: string };

// 同一条 analysis_report_saved 事件载荷不可变，按事件对象缓存校验结果，避免每次渲染重复跑 Ajv。
const decodedReportRefCache = new WeakMap<Event, AnalysisReportRef | null>();

function readReportRef(event: Event): AnalysisReportRef | null {
  if (decodedReportRefCache.has(event)) return decodedReportRefCache.get(event) ?? null;
  let reference: AnalysisReportRef | null = null;
  try {
    reference = decodeContract<AnalysisReportRef>("AnalysisReportRef", event.payload);
  } catch {
    /* 无效通知不能生成可用报告入口，正式报告仍以读取接口为准。 */
  }
  decodedReportRefCache.set(event, reference);
  return reference;
}

const queryResultText: Record<string, string> = {
  succeeded: "查询完成",
  failed: "查询失败",
  cancelled: "查询已停止",
};

// 确认后查询留在原位；完成事件单独通知，避免结果晚到时重排正在阅读的对话。
export function conversationItems(snapshot: Snapshot, queries: QueryView[]): ConversationItem[] {
  const items: ConversationItem[] = snapshot.messages.map((message, index) => ({
    kind: "message",
    key: "message:" + (message.message_id ?? message.attempt_id ?? index),
    sequence: BigInt(message.event_seq ?? "0"),
    message,
  }));

  const firstQueryChangedSeq = new Map<string, string>();
  const firstQueryResultEvent = new Map<string, Event>();
  const firstReportSavedSeq = new Map<string, string>();
  const reports = new Map<string, AnalysisReportRef>();

  for (const event of snapshot.events) {
    if (event.type === "query_changed") {
      const queryId = event.payload.query_id;
      if (typeof queryId === "string" && !firstQueryChangedSeq.has(queryId)) {
        firstQueryChangedSeq.set(queryId, event.event_seq);
      }
    } else if (event.type === "query_result") {
      const queryId = event.payload.query_id;
      if (typeof queryId === "string" && !firstQueryResultEvent.has(queryId)) {
        firstQueryResultEvent.set(queryId, event);
      }
    } else if (event.type === "analysis_report_saved") {
      const reportId = event.payload.report_id;
      if (typeof reportId === "string" && !firstReportSavedSeq.has(reportId)) {
        firstReportSavedSeq.set(reportId, event.event_seq);
      }
      const reference = readReportRef(event);
      if (reference && reference.conversation_id === snapshot.conversation_id) {
        reports.set(reference.report_id, reference);
      }
    }
  }

  for (const query of queries) {
    // §6.3：持久首次query_changed锚点优先；旧记录无锚点时退回已加载页的最早事件，补页只可能前移一次，不为后续事件页覆盖。
    const anchored = query.timeline_event_seq ?? firstQueryChangedSeq.get(query.id) ?? "0";
    items.push({ kind: "query", key: "query:" + query.id, sequence: BigInt(anchored), query });
    const completed = firstQueryResultEvent.get(query.id);
    const text = completed ? queryResultText[String(completed.payload.state)] : undefined;
    if (completed && text) {
      items.push({ kind: "query_notice", key: "query-notice:" + query.id, sequence: BigInt(completed.event_seq), query, text });
    }
  }

  const tasksById = new Map<string, Snapshot["tasks"][number]>();
  const anchorTaskByReportId = new Map<string, Snapshot["tasks"][number]>();
  for (const task of snapshot.tasks) {
    tasksById.set(task.id, task);
    if (task.report_ref) {
      reports.set(task.report_ref.report_id, task.report_ref);
      if (!anchorTaskByReportId.has(task.report_ref.report_id)) {
        anchorTaskByReportId.set(task.report_ref.report_id, task);
      }
    }
  }

  for (const reference of reports.values()) {
    const task = tasksById.get(reference.task_id);
    // §5：持久首次保存锚点只在任务report_ref与当前卡片一致时生效，不能仅凭task_id套用；
    // 旧记录缺锚点时回退已加载页事件，再回退0，补页只可能前移一次。
    const anchorTask = anchorTaskByReportId.get(reference.report_id);
    const anchored = anchorTask?.report_timeline_event_seq ?? firstReportSavedSeq.get(reference.report_id) ?? "0";
    items.push({
      kind: "report",
      key: "report:" + reference.report_id,
      sequence: BigInt(anchored),
      reference,
      conditionChanged: task !== undefined && task.condition_version !== reference.condition_version,
    });
  }
  return items.sort((a, b) => a.sequence < b.sequence ? -1 : a.sequence > b.sequence ? 1 : 0);
}

export function displayUserMessage(text: string, tasks: Snapshot["tasks"]): { text: string; subject?: string } {
  const prefix = /^\[task:([A-Za-z0-9_-]+)\]\s*/.exec(text);
  const task = prefix && tasks.find(task => task.id === prefix[1]);
  return task && prefix ? { text: text.slice(prefix[0].length), subject: task.text_unavailable ? "任务目标暂不可用" : task.goal } : { text };
}

function messageIdentity(message: ChatMessage): string {
  return message.role === "user"
    ? "user:" + (message.message_id ?? "")
    : "assistant:" + (message.attempt_id ?? "");
}

function sameMessage(left: ChatMessage, right: ChatMessage): boolean {
  return left.role === right.role
    && left.text === right.text
    && left.committed === right.committed
    && left.message_id === right.message_id
    && left.attempt_id === right.attempt_id
    && left.output_id === right.output_id
    && left.event_seq === right.event_seq;
}

// 复用未变化的历史消息对象引用，配合 React.memo 避免整段对话在流式追加或刷新时重建。
function reuseUnchangedMessages(previous: ChatMessage[] | undefined, next: ChatMessage[]): ChatMessage[] {
  if (!previous?.length) return next;
  const byId = new Map<string, ChatMessage>();
  for (const message of previous) byId.set(messageIdentity(message), message);
  let changed = previous.length !== next.length;
  const stabilized = next.map((message, index) => {
    const existing = byId.get(messageIdentity(message));
    if (existing && sameMessage(existing, message)) {
      if (previous[index] !== existing) changed = true;
      return existing;
    }
    changed = true;
    return message;
  });
  return changed ? stabilized : previous;
}

// 展示投影覆盖所有已加载页。完整回答替代同次流式片段，恢复回答隐藏旧尝试。
export function projectMessages(events: Event[]): ChatMessage[] {
  const hidden = new Set(events.filter(e => e.type === "assistant_replaced").map(e => String(e.payload.replaces_attempt_id)));
  const messages = new Map<string, ChatMessage>();
  for (const event of events) {
    const p = event.payload;
    if (event.type === "message") {
      messages.set("user:" + p.message_id, { role: "user", message_id: String(p.message_id), text: String(p.text), committed: true, attempt_id: null, event_seq: event.event_seq });
    } else if ((event.type === "assistant_delta" || event.type === "assistant_committed") && !hidden.has(String(p.attempt_id))) {
      const key = "assistant:" + p.attempt_id;
      const previous = messages.get(key);
      const committed = event.type === "assistant_committed";
      if (previous?.committed || (!committed && p.projection_state === "committed") || p.projection_state === "superseded") continue;
      messages.set(key, {
        role: "assistant",
        attempt_id: String(p.attempt_id),
        output_id: typeof p.output_id === "string" ? p.output_id : null,
        text: committed ? String(p.text) : (previous?.text ?? "") + String(p.text),
        committed,
        event_seq: previous?.event_seq ?? event.event_seq,
      });
    }
  }
  return [...messages.values()].sort((a, b) => BigInt(a.event_seq ?? "0") < BigInt(b.event_seq ?? "0") ? -1 : 1);
}

type ConversationSnapshot = Snapshot & { output_projections?: LoadedOutputRange[] };
const outputRangeKey = (range: LoadedOutputRange) => JSON.stringify([range.attempt_id, range.first_event_seq, range.last_event_seq]);
const assistantEvent = (event: Event) => event.type === "assistant_delta" || event.type === "assistant_committed" || event.type === "assistant_replaced";
const affectsMessageProjection = (event: Event) => event.type === "message" || assistantEvent(event);

function applyDeltaBatchToMessages(
  previousEvents: Event[],
  previousMessages: ChatMessage[],
  deltas: Event[],
): ChatMessage[] {
  let hidden: Set<string> | null = null;
  let nextMessages: ChatMessage[] | null = null;
  const ensureHidden = () => {
    if (!hidden) {
      hidden = new Set<string>();
      for (const event of previousEvents) {
        if (event.type === "assistant_replaced") hidden.add(String(event.payload.replaces_attempt_id));
      }
    }
    return hidden;
  };
  for (const event of deltas) {
    const p = event.payload;
    if (p.projection_state === "committed" || p.projection_state === "superseded") continue;
    const attemptId = String(p.attempt_id);
    if (ensureHidden().has(attemptId)) continue;
    const list = nextMessages ?? previousMessages;
    let targetIndex = -1;
    for (let i = list.length - 1; i >= 0; i--) {
      if (list[i].role === "assistant" && list[i].attempt_id === attemptId) {
        targetIndex = i;
        break;
      }
    }
    if (targetIndex >= 0) {
      const existing = list[targetIndex];
      if (existing.committed) continue;
      if (!nextMessages) nextMessages = previousMessages.slice();
      nextMessages[targetIndex] = {
        ...existing,
        output_id: typeof p.output_id === "string" ? p.output_id : null,
        text: existing.text + String(p.text),
      };
    } else {
      if (!nextMessages) nextMessages = previousMessages.slice();
      const created: ChatMessage = {
        role: "assistant",
        attempt_id: attemptId,
        output_id: typeof p.output_id === "string" ? p.output_id : null,
        text: String(p.text),
        committed: false,
        event_seq: event.event_seq,
      };
      const lastSeq = nextMessages.length ? BigInt(nextMessages[nextMessages.length - 1].event_seq ?? "0") : -1n;
      nextMessages.push(created);
      if (BigInt(event.event_seq) < lastSeq) {
        nextMessages.sort((a, b) => BigInt(a.event_seq ?? "0") < BigInt(b.event_seq ?? "0") ? -1 : 1);
      }
    }
  }
  return nextMessages ?? previousMessages;
}

export function appendLiveEvents(snapshot: ConversationSnapshot, incoming: Event[]): ConversationSnapshot {
  if (incoming.length === 0) return snapshot;
  let lastSeq = BigInt(snapshot.last_event_seq ?? "0");
  const accepted: Event[] = [];
  for (const event of incoming) {
    if (event.conversation_id !== snapshot.conversation_id) continue;
    const seq = BigInt(event.event_seq);
    if (seq <= lastSeq) continue;
    lastSeq = seq;
    accepted.push(event);
  }
  if (accepted.length === 0) return snapshot;

  const events = snapshot.events.concat(accepted);
  let messages: ChatMessage[];
  if (accepted.every(event => !affectsMessageProjection(event))) {
    messages = snapshot.messages;
  } else if (accepted.every(event => event.type === "assistant_delta")) {
    messages = applyDeltaBatchToMessages(snapshot.events, snapshot.messages, accepted);
  } else {
    messages = reuseUnchangedMessages(snapshot.messages, projectMessages(events));
  }

  return {
    ...snapshot,
    events,
    messages,
    first_event_seq: snapshot.first_event_seq === "0" ? accepted[0].event_seq : snapshot.first_event_seq,
    last_event_seq: accepted[accepted.length - 1].event_seq,
    has_newer: false,
  };
}

export function appendLiveEvent(snapshot: ConversationSnapshot, event: Event): ConversationSnapshot {
  return appendLiveEvents(snapshot, [event]);
}

// 只在实际连续缓存区间内合并同一attempt，不能用全局min/max吞掉尚未读过的页。
export function loadedOutputRanges(snapshot: ConversationSnapshot): LoadedOutputRange[] {
  const ranges: LoadedOutputRange[] = [];
  const current = new Map<string, LoadedOutputRange>();
  let previous: bigint | undefined;
  for (const event of snapshot.events) {
    const sequence = BigInt(event.event_seq);
    if (previous !== undefined && sequence !== previous + 1n) current.clear();
    previous = sequence;
    if (!assistantEvent(event) || typeof event.payload.attempt_id !== "string") continue;
    const attempt = event.payload.attempt_id;
    const range = current.get(attempt);
    if (range) range.last_event_seq = event.event_seq;
    else {
      const next = { attempt_id: attempt, first_event_seq: event.event_seq, last_event_seq: event.event_seq };
      current.set(attempt, next);
      ranges.push(next);
    }
  }
  const fingerprints = new Map((snapshot.output_projections ?? []).map(range => [outputRangeKey(range), range.projection_fingerprint]));
  return ranges.map(range => {
    const fingerprint = fingerprints.get(outputRangeKey(range));
    return fingerprint ? { ...range, projection_fingerprint: fingerprint } : range;
  });
}

export function mergeSnapshot(previous: ConversationSnapshot | null, incoming: Snapshot | SnapshotRefresh, older = false): ConversationSnapshot {
  const sameConversation = previous?.conversation_id === incoming.conversation_id;
  if (!sameConversation) previous = null;
  const projections: OutputProjection[] = "output_projections" in incoming ? incoming.output_projections : [];
  if (previous && !incoming.events.length && !older && projections.every(projection => projection.projection_result === "unchanged") &&
      JSON.stringify(previous.tasks) === JSON.stringify(incoming.tasks) && JSON.stringify(previous.runs) === JSON.stringify(incoming.runs) &&
      previous.has_newer === incoming.has_newer) return previous;
  const bySeq = new Map((previous?.events ?? []).map(event => [event.event_seq, event]));
  for (const event of incoming.events) bySeq.set(event.event_seq, event);
  for (const projection of projections) {
    if (projection.projection_result === "unchanged") continue;
    const first = BigInt(projection.first_event_seq), last = BigInt(projection.last_event_seq);
    for (const [sequence, event] of bySeq) {
      if (assistantEvent(event) && event.payload.attempt_id === projection.attempt_id && BigInt(sequence) >= first && BigInt(sequence) <= last) bySeq.delete(sequence);
    }
    if (projection.projection_result === "replace") for (const event of projection.events!) bySeq.set(event.event_seq, event);
  }
  const events = [...bySeq.values()].sort((a, b) => BigInt(a.event_seq) < BigInt(b.event_seq) ? -1 : 1);
  // 游标描述实际分页读取；投影删除事件后也不能从展示数组反算游标。
  let first = previous?.first_event_seq ?? "0", last = previous?.last_event_seq ?? "0";
  if (incoming.events.length) {
    const pageFirst = incoming.first_event_seq ?? incoming.events[0].event_seq;
    const pageLast = incoming.last_event_seq ?? incoming.events.at(-1)!.event_seq;
    if (first === "0" || BigInt(pageFirst) < BigInt(first)) first = pageFirst;
    if (BigInt(pageLast) > BigInt(last)) last = pageLast;
  }
  const fingerprints = new Map((previous?.output_projections ?? []).map(range => [outputRangeKey(range), range]));
  for (const projection of projections) fingerprints.set(outputRangeKey(projection), {
    attempt_id: projection.attempt_id, first_event_seq: projection.first_event_seq, last_event_seq: projection.last_event_seq,
    projection_fingerprint: projection.projection_fingerprint,
  });
  const next: ConversationSnapshot = {
    ...(older && previous ? previous : incoming),
    events,
    messages: reuseUnchangedMessages(previous?.messages, projectMessages(events)),
    first_event_seq: first,
    last_event_seq: last,
    has_older: older || !previous ? incoming.has_older : previous.has_older,
    has_newer: older && previous ? previous.has_newer : incoming.has_newer,
    output_projections: [...fingerprints.values()],
  };
  next.output_projections = loadedOutputRanges(next);
  return next;
}
