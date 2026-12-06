import { useEffect, useRef, useState } from "react";
import type { Event, QueryList, WorkbenchUpdate } from "../../../../../packages/contracts/generated/boundary.ts";
import { decodeContract } from "../../../../../packages/contracts/validate.ts";
import { api, ApiError } from "../../shared/api.ts";
import { preloadMarkdownRenderer } from "../../shared/MarkdownContent.tsx";
import { appendLiveEvents, loadedOutputRanges, mergeSnapshot } from "./conversation-timeline.ts";

const emptyQueries: QueryList = { queries: [], confirmation_blocked: false };
type ConversationSnapshot = ReturnType<typeof mergeSnapshot>;
type ScheduledFlush = { kind: "raf"; id: number } | { kind: "timeout"; id: number };

export function useLiveConversation(cid: string | null, space: string, user: string) {
  const [snapshot, setSnapshot] = useState<ConversationSnapshot | null>(null);
  const [queries, setQueries] = useState(emptyQueries);
  const [syncUnavailable, setSyncUnavailable] = useState(false);
  const [loadingOlder, setLoadingOlder] = useState(false);
  const [authorityRevision, setAuthorityRevision] = useState(0);
  const requestOlder = useRef<() => void>(() => {});
  const requestReconnect = useRef<() => void>(() => {});

  useEffect(() => {
    setSnapshot(null);
    setQueries(emptyQueries);
    setLoadingOlder(false);
    setSyncUnavailable(false);
    if (!cid) return;
    let disposed = false;
    let requestController = new AbortController();
    let current: ConversationSnapshot | null = null;
    let currentQueriesJson = JSON.stringify(emptyQueries);
    let source: EventSource | undefined;
    let reading: "latest" | "older" | null = null;
    let olderPending = false;
    let gap = false;
    let published = false;
    let retry: ReturnType<typeof setTimeout> | undefined;
    let retryDelay = 1000;
    let recheckAuthority = false;
    let pendingDeltas: Event[] = [];
    let scheduledFlush: ScheduledFlush | null = null;

    const cancelScheduledFlush = () => {
      if (!scheduledFlush) return;
      if (scheduledFlush.kind === "raf") window.cancelAnimationFrame(scheduledFlush.id);
      else window.clearTimeout(scheduledFlush.id);
      scheduledFlush = null;
    };

    const update = (next: ConversationSnapshot) => {
      current = next;
      if (published) setSnapshot(next);
    };

    const applyQueryList = (next: QueryList) => {
      const serialized = JSON.stringify(next);
      if (serialized === currentQueriesJson) return;
      currentQueriesJson = serialized;
      setQueries(next);
    };

    // 高频 assistant_delta 按浏览器绘制帧合并提交；任何非 delta 事件或刷新前先同步冲刷，确保顺序完整且不丢字。
    const flushPendingDeltas = () => {
      cancelScheduledFlush();
      if (pendingDeltas.length === 0 || !current || disposed) {
        pendingDeltas = [];
        return;
      }
      const batch = pendingDeltas;
      pendingDeltas = [];
      const next = appendLiveEvents(current, batch);
      if (next !== current) update(next);
    };

    const scheduleDeltaFlush = () => {
      if (scheduledFlush !== null) return;
      if (document.hidden) {
        const id = window.setTimeout(() => {
          scheduledFlush = null;
          flushPendingDeltas();
        }, 16);
        scheduledFlush = { kind: "timeout", id };
      } else {
        const id = window.requestAnimationFrame(() => {
          scheduledFlush = null;
          flushPendingDeltas();
        });
        scheduledFlush = { kind: "raf", id };
      }
    };

    const closeStream = () => {
      cancelScheduledFlush();
      pendingDeltas = [];
      requestController.abort();
      requestController = new AbortController();
      clearTimeout(retry);
      source?.close();
      source = undefined;
      reading = null;
      olderPending = false;
      gap = false;
      current = null;
      currentQueriesJson = JSON.stringify(emptyQueries);
      setSnapshot(null);
      setQueries(emptyQueries);
      setLoadingOlder(false);
      setAuthorityRevision(value => value + 1);
      setSyncUnavailable(true);
    };

    const reconnect = () => {
      if (disposed) return;
      flushPendingDeltas();
      clearTimeout(retry);
      source?.close();
      source = undefined;
      if (reading) gap = true;
      else void readSnapshot();
    };

    const scheduleReconnect = () => {
      flushPendingDeltas();
      source?.close();
      source = undefined;
      clearTimeout(retry);
      retry = setTimeout(reconnect, retryDelay);
      retryDelay = Math.min(retryDelay * 2, 5000);
    };

    const readSnapshot = async (older = false) => {
      flushPendingDeltas();
      if (disposed || (older && !current?.has_older)) return;
      if (reading) {
        if (older && reading === "latest") olderPending = true;
        return;
      }
      const { signal } = requestController;
      reading = older ? "older" : "latest";
      let merged = false;
      if (older) setLoadingOlder(true);
      try {
        const isInitialLoad = !older && current === null;
        if (isInitialLoad) {
          // 首次打开或切换会话时并行拉取快照、查询列表并预热 Markdown 渲染器，消除等待 SSE 建连的串行瀑布，同时保证正文与查询卡同帧到达。
          const [next, initialQueries] = await Promise.all([
            api("SnapshotRefresh", "/conversations/" + cid + "/snapshot", "POST", {
              loaded_outputs: [],
            }, undefined, signal),
            api("QueryList", "/conversations/" + cid + "/queries", "GET", undefined, undefined, signal),
            preloadMarkdownRenderer(),
          ]);
          if (disposed || signal.aborted) return;
          applyQueryList(initialQueries);
          published = true;
          retryDelay = 1000;
          update(mergeSnapshot(current, next, false));
          merged = true;
          setSyncUnavailable(false);
          if (recheckAuthority) {
            recheckAuthority = false;
            setAuthorityRevision(value => value + 1);
          }
          connect();
        } else {
          const next = await api("SnapshotRefresh", "/conversations/" + cid + "/snapshot", "POST", {
            loaded_outputs: current ? loadedOutputRanges(current) : [],
            ...(older ? { before_seq: current?.first_event_seq } : current ? { after_seq: current.last_event_seq } : {}),
          }, undefined, signal);
          if (disposed || signal.aborted) return;
          flushPendingDeltas();
          update(mergeSnapshot(current, next, older));
          merged = true;
          setSyncUnavailable(false);
          if (!older) {
            if (recheckAuthority) {
              recheckAuthority = false;
              setAuthorityRevision(value => value + 1);
            }
            connect();
          }
        }
      } catch (error) {
        if (disposed || signal.aborted) return;
        if (error instanceof ApiError && ["unauthenticated", "forbidden", "not_available"].includes(error.code)) {
          closeStream();
        } else {
          setSyncUnavailable(true);
          if (!older && !source) scheduleReconnect();
        }
      } finally {
        if (!signal.aborted) reading = null;
        if (!disposed && !signal.aborted) {
          if (older) setLoadingOlder(false);
          if (gap) {
            gap = false;
            reconnect();
          } else if (olderPending && merged) {
            olderPending = false;
            void readSnapshot(true);
          }
        }
      }
    };

    const connect = () => {
      flushPendingDeltas();
      if (disposed || source || !current) return;
      const stream = new EventSource("/api/conversations/" + cid + "/events?view=workbench&after_seq=" + current.last_event_seq);
      source = stream;
      let opened = false;
      let interrupted = false;
      const unavailable = () => {
        flushPendingDeltas();
        setSyncUnavailable(true);
        if (!published && current) {
          published = true;
          setSnapshot(current);
        }
        recheckAuthority = true;
      };
      const invalidFrame = () => {
        unavailable();
        scheduleReconnect();
      };
      stream.onopen = () => {
        if (opened || interrupted) {
          // 断开期间可能漏掉不带事件序号的权限变化，已展示段落按当前权限补读。
          recheckAuthority = true;
          reconnect();
          return;
        }
        opened = true;
      };
      stream.onmessage = message => {
        if (!current || disposed) return;
        try {
          const event = decodeContract<Event>("Event", JSON.parse(message.data));
          if (event.type === "assistant_delta") {
            pendingDeltas.push(event);
            scheduleDeltaFlush();
            return;
          }
          cancelScheduledFlush();
          const batch = pendingDeltas;
          pendingDeltas = [];
          batch.push(event);
          const next = appendLiveEvents(current, batch);
          if (next !== current) update(next);
        } catch {
          invalidFrame();
        }
      };
      stream.addEventListener("workbench_state", message => {
        if (!current || disposed) return;
        try {
          const next = decodeContract<WorkbenchUpdate>("WorkbenchUpdate", JSON.parse(message.data));
          flushPendingDeltas();
          if (next.query_list) {
            // 首次展示正文时，查询卡与重复 SQL 的折叠依据必须一同到达。
            applyQueryList(next.query_list);
            published = true;
            retryDelay = 1000;
            setSyncUnavailable(false);
          }
          const nextTasks = next.tasks ?? current.tasks;
          const nextRuns = next.runs ?? current.runs;
          const tasksChanged = next.tasks !== undefined && JSON.stringify(current.tasks) !== JSON.stringify(nextTasks);
          const runsChanged = next.runs !== undefined && JSON.stringify(current.runs) !== JSON.stringify(nextRuns);
          if (tasksChanged || runsChanged) {
            update({
              ...current,
              tasks: tasksChanged ? nextTasks : current.tasks,
              runs: runsChanged ? nextRuns : current.runs,
            });
          }
        } catch {
          invalidFrame();
        }
      });
      stream.addEventListener("lagged", message => {
        if (message.data === '{"reason":"authority_changed"}') setAuthorityRevision(value => value + 1);
        reconnect();
      });
      stream.addEventListener("stream_closed", closeStream);
      stream.onerror = () => {
        interrupted = true;
        unavailable();
        if (stream.readyState === EventSource.CLOSED) {
          scheduleReconnect();
        }
      };
    };

    requestOlder.current = () => void readSnapshot(true);
    requestReconnect.current = reconnect;
    void readSnapshot();
    return () => {
      disposed = true;
      cancelScheduledFlush();
      pendingDeltas = [];
      requestController.abort();
      clearTimeout(retry);
      source?.close();
      requestOlder.current = () => {};
      requestReconnect.current = () => {};
    };
  }, [cid, space, user]);

  return { snapshot, queries, loadingOlder, syncUnavailable, authorityRevision, requestOlder, requestReconnect };
}
