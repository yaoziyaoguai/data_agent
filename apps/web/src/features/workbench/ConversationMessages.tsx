import { memo, useMemo } from "react";
import type {
  AnalysisReportRef,
  Event,
  QueryView,
  RunSnapshot,
  Snapshot,
} from "../../../../../packages/contracts/generated/boundary.ts";
import type { ObjectReferenceLabels } from "../../shared/markdown-object-references.ts";
import { AssistantMessage } from "./AssistantMessage.tsx";
import { QueryCard } from "./QueryCard.tsx";
import { CompletedRunSteps } from "./RunActivity.tsx";
import { conversationItems, displayUserMessage } from "./conversation-timeline.ts";
import { runFailureReason } from "./run-failure-reason.ts";

const exampleQuestions = [
  "查2026年9月语音任务达成率",
  "ASR耗时怎样统计",
  "语音交互链路有哪些表",
];

function scrollToQueryCard(queryId: string) {
  const target = document.getElementById("query-" + queryId);
  const previous = target?.closest<HTMLDetailsElement>("details.previous-query");
  if (previous) previous.open = true;
  target?.scrollIntoView({ block: "start" });
  target?.focus({ preventScroll: true });
}

const WelcomePanel = memo(function WelcomePanel({ onDraftInput }: { onDraftInput: (value: string) => void }) {
  return (
    <div className="welcome">
      <h1>
        把数据问题，
        <br />
        说清楚。
      </h1>
      <p>
        查口径、写 SQL、分析结果。
        <br />
        同一个对话，可以一直聊下去。
      </p>
      <div className="example-grid">
        {exampleQuestions.map(question => (
          <button
            key={question}
            className="example"
            onClick={() => onDraftInput(question)}
          >
            {question} ↗
          </button>
        ))}
      </div>
    </div>
  );
});

const MessageRow = memo(function MessageRow({
  role,
  text,
  committed,
  statusLabel,
  replySubject,
  savedSql,
  objectReferences,
  cid,
  finishedRunId,
  authorityRevision,
}: {
  role: "user" | "assistant";
  text: string;
  committed: boolean;
  statusLabel: string | null;
  replySubject?: string;
  savedSql: string[];
  objectReferences?: ObjectReferenceLabels;
  cid: string | null;
  finishedRunId?: string;
  authorityRevision: number;
}) {
  return (
    <article className={"message " + role}>
      <div className="message-label">
        {role === "user" ? "你" : "Data Agent"}
        {!committed && statusLabel && (
          <span> · {statusLabel}</span>
        )}
      </div>
      {role === "assistant" ? (
        <>
          <AssistantMessage text={text} savedSql={savedSql} objectReferences={objectReferences} />
          {cid && committed && finishedRunId && (
            <CompletedRunSteps
              key={finishedRunId}
              cid={cid}
              runId={finishedRunId}
              authorityRevision={authorityRevision}
            />
          )}
        </>
      ) : (
        <>
          {replySubject && <small className="reply-subject">针对：{replySubject}</small>}
          <p>{text}</p>
        </>
      )}
    </article>
  );
});

const QueryMessageRow = memo(function QueryMessageRow({
  query,
  authorityRevision,
  onOpenEvidence,
  onOpenResults,
  onPrefetchResults,
  onPrefetchEvidence,
}: {
  query: QueryView;
  authorityRevision: number;
  onOpenEvidence: (id: string, summary?: string, version?: string) => void;
  onOpenResults: (queryId: string) => void;
  onPrefetchResults: () => void;
  onPrefetchEvidence: () => void;
}) {
  return (
    <div className="message assistant query-message">
      <div className="message-label">Data Agent · 查询</div>
      <QueryCard
        query={query}
        authorityRevision={authorityRevision}
        onEvidence={onOpenEvidence}
        onOpenResults={onOpenResults}
        onPrefetchResults={onPrefetchResults}
        onPrefetchEvidence={onPrefetchEvidence}
      />
    </div>
  );
});

const QueryNoticeRow = memo(function QueryNoticeRow({
  text,
  query,
}: {
  text: string;
  query: QueryView;
}) {
  return (
    <div className="query-notice" role="status">
      <span>{text} · {query.text_unavailable ? "来源不可用" : query.summary}</span>
      <button className="text-link" onClick={() => scrollToQueryCard(query.id)}>
        {query.text_unavailable ? "查看状态" : query.execution_state === "succeeded" ? "查看结果" : "查看查询"}
      </button>
    </div>
  );
});

const ReportNoticeRow = memo(function ReportNoticeRow({
  reference,
  conditionChanged,
  onOpenReport,
  onPrefetchReport,
}: {
  reference: AnalysisReportRef;
  conditionChanged: boolean;
  onOpenReport: (reference: AnalysisReportRef) => void;
  onPrefetchReport: () => void;
}) {
  return (
    <div className="report-notice" role="status">
      <span>{conditionChanged ? "分析条件已更新，报告需重新整理" : "分析报告已保存"}</span>
      <button
        className="text-link"
        onMouseEnter={onPrefetchReport}
        onFocus={onPrefetchReport}
        onClick={() => onOpenReport(reference)}
      >
        查看分析报告
      </button>
    </div>
  );
});

export const ConversationMessages = memo(function ConversationMessages({
  cid,
  snapshot,
  queries,
  loadingConversation,
  canLoadOlder,
  hasActiveRun,
  latestRunState,
  failedInputs,
  appliedMessageIds,
  finishedRuns,
  objectReferences,
  hasObjectReferences,
  showTechnicalIds,
  savedSql,
  authorityRevision,
  onToggleTechnicalIds,
  onLoadOlder,
  onDraftInput,
  onOpenEvidence,
  onOpenResults,
  onOpenReport,
  onWithdraw,
  onPrefetchReport,
  onPrefetchResults,
  onPrefetchEvidence,
}: {
  cid: string | null;
  snapshot: Snapshot | null;
  queries: QueryView[];
  loadingConversation: boolean;
  canLoadOlder?: boolean;
  hasActiveRun: boolean;
  latestRunState?: RunSnapshot["state"];
  failedInputs: Event[];
  appliedMessageIds: string[];
  finishedRuns: ReadonlyMap<string, string>;
  objectReferences: ObjectReferenceLabels;
  hasObjectReferences: boolean;
  showTechnicalIds: boolean;
  savedSql: string[];
  authorityRevision: number;
  onToggleTechnicalIds: () => void;
  onLoadOlder: () => void;
  onDraftInput: (value: string) => void;
  onOpenEvidence: (id: string, summary?: string, version?: string) => void;
  onOpenResults: (queryId: string) => void;
  onOpenReport: (reference: AnalysisReportRef) => void;
  onWithdraw: (messageId: string) => void;
  onPrefetchReport: () => void;
  onPrefetchResults: () => void;
  onPrefetchEvidence: () => void;
}) {
  const items = useMemo(
    () => (snapshot ? conversationItems(snapshot, queries) : []),
    [snapshot, queries],
  );
  const activeObjectReferences = showTechnicalIds ? undefined : objectReferences;
  const streamingStatusLabel = hasActiveRun ? "生成中" : "未完成";

  if (loadingConversation) {
    return (
      <div className="conversation-loading" role="status" aria-live="polite">
        正在载入对话内容…
      </div>
    );
  }
  if (!snapshot?.messages.length) {
    return <WelcomePanel onDraftInput={onDraftInput} />;
  }

  return (
    <div className="messages" aria-live="polite">
      {(hasObjectReferences || canLoadOlder) && (
        <div className="messages-toolbar">
          {hasObjectReferences && (
            <button
              type="button"
              className="text-link"
              aria-pressed={showTechnicalIds}
              onClick={onToggleTechnicalIds}
            >
              {showTechnicalIds ? "隐藏技术标识" : "显示技术标识"}
            </button>
          )}
          {canLoadOlder && (
            <button className="history-all" onClick={onLoadOlder}>
              加载更早的消息
            </button>
          )}
        </div>
      )}
      {items.map(item => {
        if (item.kind === "query") {
          return (
            <QueryMessageRow
              key={item.key}
              query={item.query}
              authorityRevision={authorityRevision}
              onOpenEvidence={onOpenEvidence}
              onOpenResults={onOpenResults}
              onPrefetchResults={onPrefetchResults}
              onPrefetchEvidence={onPrefetchEvidence}
            />
          );
        }
        if (item.kind === "query_notice") {
          return <QueryNoticeRow key={item.key} text={item.text} query={item.query} />;
        }
        if (item.kind === "report") {
          return (
            <ReportNoticeRow
              key={item.key}
              reference={item.reference}
              conditionChanged={item.conditionChanged}
              onOpenReport={onOpenReport}
              onPrefetchReport={onPrefetchReport}
            />
          );
        }
        const message = item.message;
        const display = message.role === "user" ? displayUserMessage(message.text, snapshot.tasks) : null;
        const finishedRunId = message.role === "assistant" && message.attempt_id
          ? finishedRuns.get(message.attempt_id)
          : undefined;
        return (
          <MessageRow
            key={item.key}
            role={message.role}
            text={display ? display.text : message.text}
            committed={message.committed}
            statusLabel={message.committed ? null : streamingStatusLabel}
            replySubject={display?.subject}
            savedSql={savedSql}
            objectReferences={activeObjectReferences}
            cid={cid}
            finishedRunId={finishedRunId}
            authorityRevision={authorityRevision}
          />
        );
      })}
      {failedInputs.map(event => {
        const messageId = String(event.payload.message_id);
        const reason = runFailureReason(event.payload.code);
        const alreadyApplied = appliedMessageIds.includes(messageId);
        const withdrawHint = queries.length > 0
          ? "撤回后可核对旧SQL，或重新补充条件。"
          : "撤回后可重新编辑发送，或直接补充新消息继续。";
        return (
          <p className="error" key={event.event_id}>
            这条输入未完成。{reason ? reason + " " : ""}{alreadyApplied ? "条件修改已生效，请直接补充新消息继续。" : withdrawHint}
            {!alreadyApplied && (
              <button type="button" className="error-action" onClick={() => onWithdraw(messageId)}>
                撤回未完成输入
              </button>
            )}
          </p>
        );
      })}
      {latestRunState === "failed" && failedInputs.length === 0 && (
        <p className="error">
          有一轮处理失败，已保存的记录仍可回看。可补充消息继续。
        </p>
      )}
      {latestRunState === "cancelled" && (
        <p className="quiet" role="status">
          本次生成已停止，已保存的消息仍可查看。
        </p>
      )}
    </div>
  );
});
