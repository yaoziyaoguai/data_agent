import { memo } from "react";
import type { HistoryItem } from "../../../../../packages/contracts/generated/boundary.ts";
import { conversationTitle, formatConversationCreationTime } from "./conversation-title.ts";

export const WorkbenchSidebar = memo(function WorkbenchSidebar({
  cid,
  recentHistory,
  onSelectConversation,
  onOpenHistory,
  onPrefetchHistory,
}: {
  cid: string | null;
  recentHistory: HistoryItem[];
  onSelectConversation: (id: string) => void;
  onOpenHistory: () => void;
  onPrefetchHistory: () => void;
}) {
  return (
    <>
      <div className="history-label">最近对话</div>
      <nav className="history-nav" aria-label="会话历史">
        {recentHistory.length ? recentHistory.slice(0, 12).map((item, index) => (
          <button
            key={item.id}
            aria-current={cid === item.id ? "true" : undefined}
            onClick={() => onSelectConversation(item.id)}
          >
            <span title={item.title}>{conversationTitle(item.title) || "会话 " + (recentHistory.length - index)}</span>
            {item.created_at && <small><time dateTime={item.created_at}>创建于 {formatConversationCreationTime(item.created_at)}</time></small>}
          </button>
        )) : (
          <p className="quiet history-empty">从第一个问题开始，记录会保存在这里。</p>
        )}
      </nav>
      <button
        className="history-all"
        onMouseEnter={onPrefetchHistory}
        onFocus={onPrefetchHistory}
        onClick={onOpenHistory}
      >
        查看全部会话 ↗
      </button>
    </>
  );
});
