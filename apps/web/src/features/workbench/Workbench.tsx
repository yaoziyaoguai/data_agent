import { Suspense, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, useSyncExternalStore, type ComponentProps } from "react";
import type {
  AnalysisReportRef,
  Asset,
  Event,
  HistoryItem,
  ModelSelection,
  QueryHistoryItem,
} from "../../../../../packages/contracts/generated/boundary.ts";
import { api } from "../../shared/api.ts";
import { createPreloadableComponent } from "../../shared/lazy-component.ts";
import { WorkspaceShell, type View } from "../../shared/WorkspaceShell.tsx";
import { Icon } from "../../shared/Icon.tsx";
import { conversationTitle } from "./conversation-title.ts";
import "./workbench-dock.css";
import { objectReferenceLabels } from "./object-reference-labels.ts";
import { ConversationFeed, type FeedScrollMemory } from "./ConversationFeed.tsx";
import { ConversationMessages } from "./ConversationMessages.tsx";
import { WorkbenchSidebar } from "./WorkbenchSidebar.tsx";
import {
  WorkbenchDetailDock,
  preloadAnalysisReport,
  preloadKnowledgeEvidence,
  preloadQueryResultPanel,
  type OpenWorkbenchPanel,
  type WorkbenchDetail,
} from "./WorkbenchDetailDock.tsx";
import { RunActivity } from "./RunActivity.tsx";
import { SkillSelections } from "./SkillSelections.tsx";
import { ModelSelector } from "./ModelSelector.tsx";
import { useLiveConversation } from "./useLiveConversation.ts";
import { useModelSelection } from "./useModelSelection.ts";
import { useConversationSubmission } from "./useConversationSubmission.ts";
import { describeConversationFocus } from "./run-failure-reason.ts";
import { conversationStorageKey } from "./conversation-storage.ts";
import type { ConversationHistoryModal as ConversationHistoryModalComponent } from "./ConversationHistoryModal.tsx";
import type { ConversationSkillPicker as ConversationSkillPickerComponent } from "./ConversationSkillPicker.tsx";

const wideQuery = "(min-width: 1280px)";
const dockedViewport = () => window.matchMedia(wideQuery).matches;
const subscribeViewport = (listener: () => void) => {
  const viewport = window.matchMedia(wideQuery);
  viewport.addEventListener("change", listener);
  return () => viewport.removeEventListener("change", listener);
};
const emptyFailedInputs: Event[] = [];

type HistoryModalProps = ComponentProps<typeof ConversationHistoryModalComponent>;
type SkillPickerProps = ComponentProps<typeof ConversationSkillPickerComponent>;

const historyModalLoader = createPreloadableComponent<HistoryModalProps>(() =>
  import("./ConversationHistoryModal.tsx").then(module => module.ConversationHistoryModal),
);
const skillPickerLoader = createPreloadableComponent<SkillPickerProps>(() =>
  import("./ConversationSkillPicker.tsx").then(module => module.ConversationSkillPicker),
);

function HistoryModalSlot(props: HistoryModalProps) {
  const ModalView = historyModalLoader.useComponent();
  return <Suspense fallback={null}><ModalView {...props} /></Suspense>;
}

function SkillPickerSlot(props: SkillPickerProps) {
  const PickerView = skillPickerLoader.useComponent();
  return <Suspense fallback={null}><PickerView {...props} /></Suspense>;
}

function sameRecord(left: Record<string, string>, right: Record<string, string>): boolean {
  const leftKeys = Object.keys(left);
  const rightKeys = Object.keys(right);
  if (leftKeys.length !== rightKeys.length) return false;
  for (const key of leftKeys) {
    if (!Object.hasOwn(right, key) || left[key] !== right[key]) return false;
  }
  return true;
}

function sameStringArray(left: string[], right: string[]): boolean {
  if (left.length !== right.length) return false;
  for (let i = 0; i < left.length; i++) {
    if (left[i] !== right[i]) return false;
  }
  return true;
}

export type WorkbenchProps = {
  user: string;
  space: string;
  modelLabel: string;
  onLogout: () => void;
  onView: (v: View) => void;
  onPrefetchView?: (v: View) => void;
  onSelectSkill: (asset: Asset) => Promise<string>;
  onManageSkills: () => void;
  onMaintainEvidence: (id: string) => void;
  spaceName: string;
  savedContext?: { cid: string | null; title: string; scroll: FeedScrollMemory | null } | null;
  onContextChange?: (cid: string | null, title: string) => void;
  onScrollChange?: (state: { scrollTop: number; followLatest: boolean }) => void;
  onFocusSelectorChange?: (selector: string | null) => void;
  onReturnFocusConsumed?: () => void;
};

export function Workbench({
  user,
  space,
  modelLabel,
  onLogout,
  onView,
  onPrefetchView,
  onSelectSkill,
  onManageSkills,
  onMaintainEvidence,
  spaceName,
  savedContext,
  onContextChange,
  onScrollChange,
  onFocusSelectorChange,
  onReturnFocusConsumed,
}: WorkbenchProps) {
  const [cid, setCid] = useState<string | null>(() =>
    localStorage.getItem(conversationStorageKey(space, user)),
  );
  const [showSkillPicker, setShowSkillPicker] = useState(false);
  const [skillRefreshRevision, setSkillRefreshRevision] = useState(0);
  const [recentHistory, setRecentHistory] = useState<HistoryItem[]>([]);
  const [selectedHistoryTitle, setSelectedHistoryTitle] = useState<Record<string, string>>({});
  const [appliedMessageIds, setAppliedMessageIds] = useState<string[]>([]);
  const [error, setError] = useState("");
  const [showHistory, setShowHistory] = useState(false);
  const mounted = useRef(true);
  const textarea = useRef<HTMLTextAreaElement>(null);
  const activeConversation = useRef(cid);
  activeConversation.current = cid;

  const model = useModelSelection(space, user, cid);
  const { snapshot, queries, loadingOlder, syncUnavailable, authorityRevision, requestOlder, requestReconnect } = useLiveConversation(cid, space, user);

  const refreshHistory = useCallback(async () => {
    const page = await api("History", "/conversations?q=");
    if (mounted.current) setRecentHistory(page.conversations);
  }, []);

  useEffect(() => {
    mounted.current = true;
    void refreshHistory().catch(() => {});
    return () => { mounted.current = false; };
  }, [refreshHistory, space, user]);

  useEffect(() => {
    setError("");
    setAppliedMessageIds([]);
  }, [cid, space, user]);

  const submission = useConversationSubmission({
    space,
    user,
    cid,
    setCid,
    modelSelection: model.selection,
    modelReady: model.ready,
    afterMessageSaved: model.afterMessageSaved,
    refreshHistory,
    textareaRef: textarea,
    setError,
  });

  const technicalIdsKey = "data-agent.technical-identifiers." + JSON.stringify([space, user]);
  const [showTechnicalIds, setShowTechnicalIds] = useState(() => localStorage.getItem(technicalIdsKey) === "true");
  useEffect(() => { setShowTechnicalIds(localStorage.getItem(technicalIdsKey) === "true"); }, [technicalIdsKey]);

  // 对象引用表与已保存 SQL 保持值稳定引用，流式 assistant_delta 到达时不触发历史消息的 Markdown 重解析。
  const objectReferencesRef = useRef<Record<string, string>>({});
  const objectReferences = useMemo(() => {
    const computed = objectReferenceLabels(snapshot, queries.queries);
    if (sameRecord(objectReferencesRef.current, computed)) return objectReferencesRef.current;
    objectReferencesRef.current = computed;
    return computed;
  }, [snapshot, queries.queries]);
  const hasObjectReferences = Object.keys(objectReferences).length > 0;

  const savedSqlRef = useRef<string[]>([]);
  const savedSql = useMemo(() => {
    const computed = queries.queries.flatMap(query => query.sql ? [query.sql] : []);
    if (sameStringArray(savedSqlRef.current, computed)) return savedSqlRef.current;
    savedSqlRef.current = computed;
    return computed;
  }, [queries.queries]);

  const pendingQueryJump = useRef<string | null>(null);
  const docked = useSyncExternalStore(subscribeViewport, dockedViewport, () => false);
  const [dockWidth, setDockWidth] = useState(48);
  const dock = useRef<HTMLDivElement>(null);
  const returnPanelFocus = useRef<{ opener: HTMLElement | null } | null>(null);
  const focusMovedWithinDock = useRef(false);
  const [panel, setPanel] = useState<OpenWorkbenchPanel | null>(null);
  const open = panel?.conversation === cid ? panel : null;

  const openPanel = useCallback((detail: WorkbenchDetail) => {
    const focused = document.activeElement;
    focusMovedWithinDock.current = Boolean(docked && focused instanceof HTMLElement && dock.current?.contains(focused));
    const view = { ...detail, opener: focused instanceof HTMLElement ? focused : null };
    setPanel(previous => {
      const views = previous?.conversation === cid ? previous.views : [];
      const next = views.some(existing => existing.kind === detail.kind)
        ? views.map(existing => existing.kind === detail.kind ? view : existing)
        : [...views, view];
      return { conversation: cid, views: next, active: detail.kind };
    });
  }, [cid, docked]);

  const closePanel = useCallback(() => {
    setPanel(previous => {
      const activePanel = previous?.conversation === cid ? previous : null;
      if (activePanel && (!docked || dock.current?.contains(document.activeElement))) {
        returnPanelFocus.current = { opener: activePanel.views.find(view => view.kind === activePanel.active)?.opener ?? null };
      }
      if (!previous) return null;
      const views = previous.views.filter(view => view.kind !== previous.active);
      const last = views.at(-1);
      return last ? { ...previous, views, active: last.kind } : null;
    });
  }, [cid, docked]);

  const clearPanel = useCallback(() => setPanel(null), []);
  const selectPanelTab = useCallback((active: WorkbenchDetail["kind"]) => {
    setPanel(previous => previous ? { ...previous, active } : null);
  }, []);
  const openEvidence = useCallback((id: string, summary?: string, version?: string) => {
    openPanel({ kind: "evidence", id, summary, version });
  }, [openPanel]);
  const openResults = useCallback((queryId: string) => {
    openPanel({ kind: "results", queryId });
  }, [openPanel]);
  const openReport = useCallback((reference: AnalysisReportRef) => {
    openPanel({ kind: "report", reference });
  }, [openPanel]);

  useEffect(() => { setPanel(null); }, [cid]);

  const loadingOlderRef = useRef(loadingOlder);
  loadingOlderRef.current = loadingOlder;
  const loadOlder = useCallback(() => {
    if (!loadingOlderRef.current) requestOlder.current();
  }, [requestOlder]);

  // U-04：定位查询卡片；未加载的事件先请求更早一页再重试，有界次数后放弃并提示。
  const jumpToQuery = useCallback((queryId: string) => {
    let attempts = 0;
    const attempt = () => {
      const target = document.getElementById("query-" + queryId);
      if (target) {
        const previous = target.closest<HTMLDetailsElement>("details.previous-query");
        if (previous) previous.open = true;
        target.scrollIntoView({ block: "start" });
        target.focus({ preventScroll: true });
        return;
      }
      if (++attempts > 10) { setError("这条查询未在当前已加载的对话内容中定位到，可在对话内继续加载更早消息后重试。"); return; }
      requestOlder.current();
      window.setTimeout(attempt, 400);
    };
    window.requestAnimationFrame(attempt);
  }, [requestOlder]);

  const openQueryFromHistory = useCallback((item: QueryHistoryItem) => {
    if (item.conversation_id === activeConversation.current) { jumpToQuery(item.id); return; }
    pendingQueryJump.current = item.id;
    setCid(item.conversation_id);
  }, [jumpToQuery]);

  useEffect(() => {
    const pendingJump = pendingQueryJump.current;
    if (!snapshot || !pendingJump) return;
    pendingQueryJump.current = null;
    jumpToQuery(pendingJump);
  }, [jumpToQuery, snapshot]);

  // ⌘/Ctrl + K 新建对话；输入法组合与文本编辑快捷键不受影响（仅监听组合键）。
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if ((event.metaKey || event.ctrlKey) && !event.altKey && event.key.toLowerCase() === "k") {
        event.preventDefault();
        submission.startNewConversation();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [submission.startNewConversation]);

  const withdraw = useCallback(async (message: string) => {
    const currentCid = activeConversation.current;
    if (!currentCid) return;
    try {
      await api(
        "MutationReceipt",
        "/conversations/" + currentCid + "/messages/" + message + "/withdraw",
        "POST",
        { operation_id: crypto.randomUUID() },
      );
    } catch (e) {
      if (e instanceof Error && e.message === "input_already_applied") {
        setAppliedMessageIds(old => old.includes(message) ? old : [...old, message]);
        setError("这条输入已经应用到任务。请补充新消息修订条件，不能撤回已经生效的修改。");
      } else {
        setError(String(e));
      }
    }
  }, []);

  const canLoadOlder = snapshot?.has_older;
  const failedInputsRef = useRef<Event[]>(emptyFailedInputs);
  const failedInputs = useMemo(() => {
    const events = snapshot?.events;
    if (!events?.length) {
      failedInputsRef.current = emptyFailedInputs;
      return emptyFailedInputs;
    }
    const withdrawn = new Set<string>();
    for (const event of events) {
      if (event.type === "message_withdrawn") withdrawn.add(String(event.payload.message_id));
    }
    const next = events.filter(event => event.type === "run_failed" && !withdrawn.has(String(event.payload.message_id)));
    if (next.length === 0) {
      failedInputsRef.current = emptyFailedInputs;
      return emptyFailedInputs;
    }
    const previous = failedInputsRef.current;
    if (previous.length === next.length && previous.every((item, index) => item.event_id === next[index].event_id)) {
      return previous;
    }
    failedInputsRef.current = next;
    return next;
  }, [snapshot?.events]);

  const currentRun = useMemo(() => snapshot?.runs.find(run => run.state === "running"), [snapshot?.runs]);
  // 阶段提示只看最新run与当前attempt；旧轮取消/失败历史沿原消息保留，不再以"本次"名义常驻。
  const latestRun = snapshot?.runs.at(-1);
  const finishedRuns = useMemo(() => {
    const map = new Map<string, string>();
    for (const run of snapshot?.runs ?? []) {
      if (run.state === "finished" && run.attempt_id) map.set(run.attempt_id, run.run_id);
    }
    return map;
  }, [snapshot?.runs]);

  const activityText = useMemo(() => {
    if (!currentRun) return "正在处理本次请求";
    if (currentRun.purpose === "query_result") return "正在解读查询结果";
    const events = snapshot?.events ?? [];
    const attemptId = currentRun.attempt_id;
    let currentAttemptStarted = false;
    let lastActivityType: string | null = null;
    // 逆序扫描在流式输出期间首步即命中，避免每个 delta 全量过滤整段历史事件。
    for (let i = events.length - 1; i >= 0; i--) {
      const event = events[i];
      const matchesAttempt = attemptId != null && event.payload.attempt_id === attemptId;
      if (!currentAttemptStarted && matchesAttempt && (event.type === "assistant_delta" || event.type === "assistant_committed")) {
        currentAttemptStarted = true;
      }
      if (lastActivityType === null && (event.type === "tool_result" || (event.type === "assistant_delta" && matchesAttempt))) {
        lastActivityType = event.type;
      }
      if (currentAttemptStarted && lastActivityType !== null) break;
    }
    const writingAnswer = currentAttemptStarted && lastActivityType === "assistant_delta";
    return writingAnswer
      ? "正在生成回答"
      : currentRun.activity_label ?? (currentAttemptStarted ? "正在生成回答" : "正在处理本次请求");
  }, [currentRun, snapshot?.events]);

  const cancel = useCallback(async () => {
    const currentCid = activeConversation.current;
    if (!currentCid || !currentRun) return;
    try {
      await api(
        "CancelReceipt",
        "/conversations/" + currentCid + "/cancel-run",
        "POST",
        { run_id: currentRun.run_id, lease_epoch: currentRun.lease_epoch },
      );
    } catch (e) {
      setError(e instanceof Error ? e.message : "停止失败");
    }
  }, [currentRun]);
  const handleStopRun = useCallback(() => { void cancel(); }, [cancel]);

  const draftInput = useCallback((value: string) => {
    submission.changeText(value);
    textarea.current?.focus();
  }, [submission.changeText]);

  const toggleTechnicalIds = useCallback(() => {
    setShowTechnicalIds(previous => {
      const next = !previous;
      localStorage.setItem(technicalIdsKey, String(next));
      return next;
    });
  }, [technicalIdsKey]);

  const handleOpenHistory = useCallback(() => setShowHistory(true), []);
  const handlePrefetchHistory = useCallback(() => { void historyModalLoader.preload(); }, []);
  const handlePrefetchSkillPicker = useCallback(() => { void skillPickerLoader.preload(); }, []);
  const handlePrefetchReport = useCallback(() => { void preloadAnalysisReport(); }, []);
  const handlePrefetchResults = useCallback(() => { void preloadQueryResultPanel(); }, []);
  const handlePrefetchEvidence = useCallback(() => { void preloadKnowledgeEvidence(); }, []);
  const handleModelChange = useCallback((selection: ModelSelection) => { void model.change(selection); }, [model.change]);
  const handleViewChange = useCallback((destination: View) => {
    setShowSkillPicker(false);
    onView(destination);
  }, [onView]);

  const side = useMemo(() => (
    <WorkbenchSidebar
      cid={cid}
      recentHistory={recentHistory}
      onSelectConversation={setCid}
      onOpenHistory={handleOpenHistory}
      onPrefetchHistory={handlePrefetchHistory}
    />
  ), [cid, handleOpenHistory, handlePrefetchHistory, recentHistory]);

  const resolvedTitle = useMemo(() => {
    if (!cid) return "新对话";
    const matched = recentHistory.find(item => item.id === cid)?.title ?? selectedHistoryTitle[cid];
    if (matched) return conversationTitle(matched) || "对话";
    if (savedContext?.cid === cid && savedContext.title) return savedContext.title;
    const firstUser = snapshot?.messages.find(m => m.role === "user")?.text;
    if (firstUser) return conversationTitle(firstUser) || "对话";
    return "正在载入对话…";
  }, [cid, recentHistory, selectedHistoryTitle, savedContext, snapshot]);

  useEffect(() => {
    onContextChange?.(cid, resolvedTitle);
  }, [cid, resolvedTitle, onContextChange]);

  const loadingConversation = cid !== null && snapshot === null && !syncUnavailable;
  const hasMessages = (snapshot?.messages.length ?? 0) > 0;
  const lastUserMessage = snapshot?.messages.findLast(message => message.role === "user");
  const latestUserMessageId = lastUserMessage?.message_id ?? lastUserMessage?.event_seq ?? null;
  const initialMemory = savedContext?.cid === cid ? savedContext.scroll : null;
  const runRevision = useMemo(
    () => snapshot?.runs.map(run => run.run_id + ":" + run.state).join(",") ?? "",
    [snapshot?.runs],
  );

  useLayoutEffect(() => {
    if (!cid && initialMemory?.restoreFocus) {
      textarea.current?.focus({ preventScroll: true });
      onReturnFocusConsumed?.();
    }
  }, [cid, initialMemory, onReturnFocusConsumed]);

  return (
    <WorkspaceShell
      user={user}
      modelLabel={model.models.find(item => item.id === model.selection?.model_id)?.label ?? modelLabel}
      onLogout={onLogout}
      view="workbench"
      onView={handleViewChange}
      onPrefetchView={onPrefetchView}
      sidebar={side}
      title={resolvedTitle}
      spaceName={spaceName}
      onNewConversation={submission.startNewConversation}
    >
      <div
        className={"workbench-detail-layout" + (open ? " has-workbench-detail" : "")}
        style={docked && open ? { gridTemplateColumns: `minmax(0, 1fr) 8px ${dockWidth}%` } : undefined}
      >
        <section
          className={"conversation " + (!cid && !hasMessages ? "empty" : "")}
          onFocusCapture={event => {
            const selector = describeConversationFocus(event.target);
            if (selector) onFocusSelectorChange?.(selector);
          }}
        >
          <ConversationFeed
            key={"feed:" + user + ":" + (cid ?? "new")}
            firstEventSeq={snapshot?.first_event_seq}
            hasMessages={hasMessages}
            hasActiveRun={Boolean(currentRun)}
            latestUserMessageId={latestUserMessageId}
            initialMemory={initialMemory}
            onScrollChange={onScrollChange}
            onReturnFocusConsumed={onReturnFocusConsumed}
          >
            <ConversationMessages
              cid={cid}
              snapshot={snapshot}
              queries={queries.queries}
              loadingConversation={loadingConversation}
              canLoadOlder={canLoadOlder}
              hasActiveRun={Boolean(currentRun)}
              latestRunState={latestRun?.state}
              failedInputs={failedInputs}
              appliedMessageIds={appliedMessageIds}
              finishedRuns={finishedRuns}
              objectReferences={objectReferences}
              hasObjectReferences={hasObjectReferences}
              showTechnicalIds={showTechnicalIds}
              savedSql={savedSql}
              authorityRevision={authorityRevision}
              onToggleTechnicalIds={toggleTechnicalIds}
              onLoadOlder={loadOlder}
              onDraftInput={draftInput}
              onOpenEvidence={openEvidence}
              onOpenResults={openResults}
              onOpenReport={openReport}
              onWithdraw={withdraw}
              onPrefetchReport={handlePrefetchReport}
              onPrefetchResults={handlePrefetchResults}
              onPrefetchEvidence={handlePrefetchEvidence}
            />
            <div className="conversation-feedback">
              {submission.pending && !submission.sending && <p className="pending-message" role="status">上一条消息的保存回执尚未确认。重试会发送原内容，保留你正在编辑的草稿。<button onClick={() => void submission.sendPending(submission.pending!)}>重试原消息</button></p>}
              {submission.unavailableSubmissionDraft !== null && <div className="pending-message" role="status">
                <p>原对话已删除或不可访问，无法继续核对原消息是否已保存。已结束这次重试；请新建对话继续。</p>
                {submission.unavailableSubmissionDraft && <details><summary>查看原对话保留的草稿</summary><textarea aria-label="原对话保留的草稿" readOnly rows={4} style={{ width: "100%" }} value={submission.unavailableSubmissionDraft} /></details>}
                <button onClick={() => submission.setUnavailableSubmissionDraft(null)}>收起此提示</button>
              </div>}
              {submission.pendingError && <p className="error" role="alert">{submission.pendingError}</p>}
              {model.error && <p role="alert" className="error model-selection-error">{model.error} <button className="text-link" onClick={() => void model.reload()}>重新读取</button></p>}
              {syncUnavailable && <p className="quiet conversation-sync" role="status">暂时无法更新对话。 <button onClick={() => requestReconnect.current()}>重新连接</button></p>}
              {error && <p role="alert" className="error conversation-error">{error}</p>}
            </div>
          </ConversationFeed>
          {currentRun && <RunActivity run={currentRun} label={activityText} onStop={handleStopRun} />}
          {cid && <SkillSelections key={"skills:" + space + ":" + user + ":" + cid} cid={cid} onManage={onManageSkills} selectionRevision={skillRefreshRevision} runRevision={runRevision} />}
          <div className="composer">
            <label className="sr-only" htmlFor="question">
              你的数据问题
            </label>
            <textarea
              ref={textarea}
              id="question"
              maxLength={32000}
              value={submission.text}
              onChange={(e) => submission.changeText(e.target.value)}
              placeholder={hasMessages ? "继续提问，或补充、纠正刚才的内容…" : "输入你的数据问题，如口径、取数或分析需求…"}
              rows={2}
              onKeyDown={(e) => {
                if (
                  e.key === "Enter" &&
                  !e.shiftKey &&
                  !e.nativeEvent.isComposing
                ) {
                  e.preventDefault();
                  void submission.submit();
                }
              }}
            />
            <div className="composer-footer">
              <div className="composer-tools">
                <button
                  type="button"
                  className="skill-selection-trigger"
                  aria-label="＋ 选用分析方法"
                  onMouseEnter={handlePrefetchSkillPicker}
                  onFocus={handlePrefetchSkillPicker}
                  onClick={() => setShowSkillPicker(true)}
                >
                  <Icon name="spark" /><span>分析方法</span>
                </button>
                <ModelSelector models={model.models} selection={model.selection} disabled={submission.sending || model.busy} onChange={handleModelChange} />
              </div>
              <button
                aria-label={submission.sending ? "保存中…" : "发送 ↑"}
                className="send-button"
                disabled={submission.sending || !!submission.pending || !!submission.pendingError || !model.ready || !submission.text.trim()}
                onClick={() => void submission.submit()}
              >
                {submission.sending ? "…" : <Icon name="up" />}
              </button>
            </div>
          </div>
          <p className="footnote">Enter 发送 · Shift + Enter 换行</p>
        </section>
        <WorkbenchDetailDock
          open={open}
          docked={docked}
          dockWidth={dockWidth}
          dockRef={dock}
          returnPanelFocusRef={returnPanelFocus}
          focusMovedWithinDockRef={focusMovedWithinDock}
          textareaRef={textarea}
          tasks={snapshot?.tasks}
          authorityRevision={authorityRevision}
          onResizeDock={setDockWidth}
          onSelectTab={selectPanelTab}
          onClosePanel={closePanel}
          onClearPanel={clearPanel}
          onJumpToQuery={jumpToQuery}
          onOpenEvidence={openEvidence}
          onMaintainEvidence={onMaintainEvidence}
          onFocusSelectorChange={onFocusSelectorChange}
        />
      </div>
      {showSkillPicker && (
        <SkillPickerSlot
          cid={cid}
          onClose={() => setShowSkillPicker(false)}
          onSelectSkill={onSelectSkill}
          onSelectionChanged={nextCid => {
            if (nextCid && nextCid !== cid) setCid(nextCid);
            setSkillRefreshRevision(value => value + 1);
          }}
          onManageSkills={onManageSkills}
        />
      )}
      {showHistory && (
        <HistoryModalSlot
          space={space}
          user={user}
          onClose={() => setShowHistory(false)}
          onSelectConversation={(id, selectedTitle) => {
            if (selectedTitle) setSelectedHistoryTitle(old => ({ ...old, [id]: selectedTitle }));
            setCid(id);
          }}
          onSelectQuery={openQueryFromHistory}
          onConversationDeleted={deletedId => {
            if (deletedId === cid) setCid(null);
            void refreshHistory().catch(() => {});
          }}
          onError={setError}
        />
      )}
    </WorkspaceShell>
  );
}
