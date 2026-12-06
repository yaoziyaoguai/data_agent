import { memo, Suspense, useLayoutEffect, type ComponentProps, type RefObject } from "react";
import type { AnalysisReportRef, Snapshot } from "../../../../../packages/contracts/generated/boundary.ts";
import { Modal } from "../../shared/Modal.tsx";
import { Tabs } from "../../shared/Tabs.tsx";
import { createPreloadableComponent } from "../../shared/lazy-component.ts";
import { preloadMarkdownRenderer } from "../../shared/MarkdownContent.tsx";
import { describeConversationFocus } from "./run-failure-reason.ts";
import type { AnalysisReport as AnalysisReportComponent } from "./AnalysisReport.tsx";
import type { QueryResultPanel as QueryResultPanelComponent } from "./QueryResultPanel.tsx";
import type { KnowledgeEvidence as KnowledgeEvidenceComponent } from "../knowledge/KnowledgeEvidence.tsx";

export type WorkbenchDetail =
  | { kind: "report"; reference: AnalysisReportRef }
  | { kind: "results"; queryId: string }
  | { kind: "evidence"; id: string; summary?: string; version?: string };

export type OpenWorkbenchPanel = {
  conversation: string | null;
  views: (WorkbenchDetail & { opener: HTMLElement | null })[];
  active: WorkbenchDetail["kind"];
};

const panelLabel: Record<WorkbenchDetail["kind"], string> = {
  report: "分析报告",
  results: "查询结果",
  evidence: "口径依据",
};

export const dockMinimum = 36;
export const dockMaximum = 60;
export const clampDockWidth = (width: number) => Math.min(dockMaximum, Math.max(dockMinimum, width));

type AnalysisReportProps = ComponentProps<typeof AnalysisReportComponent>;
type QueryResultPanelProps = ComponentProps<typeof QueryResultPanelComponent>;
type KnowledgeEvidenceProps = ComponentProps<typeof KnowledgeEvidenceComponent>;

const analysisReportLoader = createPreloadableComponent<AnalysisReportProps>(() =>
  import("./AnalysisReport.tsx").then(module => module.AnalysisReport),
);
const queryResultPanelLoader = createPreloadableComponent<QueryResultPanelProps>(() =>
  import("./QueryResultPanel.tsx").then(module => module.QueryResultPanel),
);
const knowledgeEvidenceLoader = createPreloadableComponent<KnowledgeEvidenceProps>(() =>
  import("../knowledge/KnowledgeEvidence.tsx").then(module => module.KnowledgeEvidence),
);

export function preloadAnalysisReport() {
  void preloadMarkdownRenderer();
  return analysisReportLoader.preload();
}

export function preloadQueryResultPanel() {
  return queryResultPanelLoader.preload();
}

export function preloadKnowledgeEvidence() {
  void preloadMarkdownRenderer();
  return knowledgeEvidenceLoader.preload();
}

function AnalysisReportSlot(props: AnalysisReportProps) {
  const Report = analysisReportLoader.useComponent();
  return (
    <Suspense fallback={<Modal title="分析报告" docked={props.docked} active={props.active} restoreFocusOnClose={false} closeTitle={props.closeTitle ?? props.closeLabel} className="analysis-report-dialog" closeLabel={props.closeLabel} onClose={props.onClose}><p className="report-state" role="status">正在核对报告与数据依据…</p></Modal>}>
      <Report {...props} />
    </Suspense>
  );
}

function QueryResultPanelSlot(props: QueryResultPanelProps) {
  const ResultPanel = queryResultPanelLoader.useComponent();
  return (
    <Suspense fallback={<Modal docked={props.docked} active={props.active} restoreFocusOnClose={false} closeTitle={props.closeTitle ?? props.closeLabel} title="查询结果" closeLabel={props.closeLabel} className="full-result-dialog" onClose={props.onClose}><p role="status">正在核对查询结果…</p></Modal>}>
      <ResultPanel {...props} />
    </Suspense>
  );
}

function KnowledgeEvidenceSlot(props: KnowledgeEvidenceProps) {
  const Evidence = knowledgeEvidenceLoader.useComponent();
  return (
    <Suspense fallback={<p role="status">正在读取依据…</p>}>
      <Evidence {...props} />
    </Suspense>
  );
}

export const WorkbenchDetailDock = memo(function WorkbenchDetailDock({
  open,
  docked,
  dockWidth,
  dockRef,
  returnPanelFocusRef,
  focusMovedWithinDockRef,
  textareaRef,
  tasks,
  authorityRevision,
  onResizeDock,
  onSelectTab,
  onClosePanel,
  onClearPanel,
  onJumpToQuery,
  onOpenEvidence,
  onMaintainEvidence,
  onFocusSelectorChange,
}: {
  open: OpenWorkbenchPanel | null;
  docked: boolean;
  dockWidth: number;
  dockRef: RefObject<HTMLDivElement | null>;
  returnPanelFocusRef: RefObject<{ opener: HTMLElement | null } | null>;
  focusMovedWithinDockRef: RefObject<boolean>;
  textareaRef: RefObject<HTMLTextAreaElement | null>;
  tasks?: Snapshot["tasks"];
  authorityRevision: number;
  onResizeDock: (next: number | ((previous: number) => number)) => void;
  onSelectTab: (active: WorkbenchDetail["kind"]) => void;
  onClosePanel: () => void;
  onClearPanel: () => void;
  onJumpToQuery: (queryId: string) => void;
  onOpenEvidence: (id: string, summary?: string, version?: string) => void;
  onMaintainEvidence: (id: string) => void;
  onFocusSelectorChange?: (selector: string | null) => void;
}) {
  useLayoutEffect(() => {
    const pending = returnPanelFocusRef.current;
    if (pending) {
      returnPanelFocusRef.current = null;
      const target = pending.opener?.getClientRects().length && pending.opener !== document.body
        ? pending.opener
        : dockRef.current?.querySelector<HTMLElement>('.workbench-dock-view:not([hidden]) .modal-head button')
          ?? dockRef.current?.querySelector<HTMLElement>('[role="tab"][aria-selected="true"]')
          ?? textareaRef.current;
      target?.focus({ preventScroll: true });
      return;
    }
    const activeElement = document.activeElement;
    const hiddenDockFocus =
      activeElement instanceof HTMLElement &&
      Boolean(dockRef.current?.contains(activeElement)) &&
      Boolean(activeElement.closest("[hidden]"));
    if (docked && open && (focusMovedWithinDockRef.current || !activeElement || activeElement === document.body || hiddenDockFocus)) {
      focusMovedWithinDockRef.current = false;
      const dockBack = dockRef.current?.querySelector<HTMLElement>('.workbench-dock-view:not([hidden]) .modal-head button');
      dockBack?.focus({ preventScroll: true });
    }
  }, [open, docked, dockRef, focusMovedWithinDockRef, returnPanelFocusRef, textareaRef]);

  if (!open) return null;

  return (
    <>
      {docked && (
        <div
          className="workbench-divider"
          role="separator"
          tabIndex={0}
          aria-orientation="vertical"
          aria-label="调整右侧宽度"
          aria-controls="workbench-details"
          aria-valuemin={dockMinimum}
          aria-valuemax={dockMaximum}
          aria-valuenow={dockWidth}
          onPointerDown={event => event.currentTarget.setPointerCapture(event.pointerId)}
          onPointerMove={event => {
            if (!event.currentTarget.hasPointerCapture(event.pointerId)) return;
            const layout = event.currentTarget.parentElement!.getBoundingClientRect();
            onResizeDock(clampDockWidth(Math.round((layout.right - event.clientX) * 100 / layout.width)));
          }}
          onKeyDown={event => {
            if (event.key !== "ArrowLeft" && event.key !== "ArrowRight") return;
            event.preventDefault();
            onResizeDock(width => clampDockWidth(width + (event.key === "ArrowLeft" ? 2 : -2)));
          }}
        />
      )}
      <div id="workbench-details" ref={dockRef} className={docked ? "workbench-dock-area" : undefined}>
        {docked && open.views.length > 1 && (
          <Tabs
            label="右侧工作区"
            value={open.active}
            items={open.views.map(view => ({ value: view.kind, label: panelLabel[view.kind] }))}
            onChange={onSelectTab}
          />
        )}
        {open.views.map(view => {
          const active = view.kind === open.active;
          const nextView = open.views.filter(item => item.kind !== view.kind).at(-1);
          const closeLabel = nextView ? "返回" + panelLabel[nextView.kind] : "返回对话";
          const task = view.kind === "report"
            ? tasks?.find(item => item.id === view.reference.task_id)
            : undefined;
          return (
            <div key={view.kind} className={docked ? "workbench-dock-view" : undefined} hidden={docked ? !active : undefined}>
              {view.kind === "report" && (
                <AnalysisReportSlot
                  key={view.reference.report_id}
                  reference={task?.report_ref ?? view.reference}
                  authorityRevision={authorityRevision}
                  docked={docked}
                  active={active}
                  closeLabel={closeLabel}
                  closeTitle={closeLabel}
                  currentConditionVersion={task?.condition_version}
                  onClose={onClosePanel}
                  onQuery={queryId => {
                    if (!docked) onClearPanel();
                    onJumpToQuery(queryId);
                  }}
                  onEvidence={onOpenEvidence}
                />
              )}
              {view.kind === "results" && (
                <QueryResultPanelSlot
                  key={view.queryId}
                  queryId={view.queryId}
                  authorityRevision={authorityRevision}
                  docked={docked}
                  active={active}
                  closeLabel={closeLabel}
                  closeTitle={closeLabel}
                  onClose={onClosePanel}
                />
              )}
              {view.kind === "evidence" && (
                <Modal
                  docked={docked}
                  active={active}
                  restoreFocusOnClose={false}
                  closeTitle={closeLabel}
                  title="口径依据"
                  closeLabel={closeLabel}
                  className="evidence-dialog"
                  onClose={onClosePanel}
                  footer={
                    <button
                      onClick={() => {
                        const openerSelector = describeConversationFocus(view.opener);
                        if (openerSelector) onFocusSelectorChange?.(openerSelector);
                        onClearPanel();
                        onMaintainEvidence(view.id);
                      }}
                    >
                      去维护此内容
                    </button>
                  }
                >
                  <div className="evidence-content">
                    <KnowledgeEvidenceSlot key={authorityRevision} id={view.id} version={view.version} querySummary={view.summary} />
                  </div>
                </Modal>
              )}
            </div>
          );
        })}
      </div>
    </>
  );
});
