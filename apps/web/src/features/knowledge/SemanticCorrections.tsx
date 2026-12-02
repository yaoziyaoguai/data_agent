import { useEffect, useState } from "react";
import { KnowledgeReference } from "../../shared/KnowledgeReference.tsx";
import { api } from "../../shared/api.ts";
import { semanticError as message } from "./semantic-commands.ts";
import {
  CorrectionComposer,
  type CorrectionContent,
} from "./CorrectionComposer.tsx";
import { ReviewCorrection } from "./ReviewCorrection.tsx";
import { CorrectionDiff } from "./CorrectionDiff.tsx";
import type {
  KnowledgeObject,
  Proposal,
  SemanticCorrection,
  SemanticCorrectionList,
} from "../../../../../packages/contracts/generated/boundary.ts";
const labels = {
  submitted: "待处理",
  accepted: "已接受 · 待修改",
  rejected: "已驳回",
  applied: "已保存到正式语义",
};
export function SemanticCorrections({
  user,
  revision,
  proposals,
  canApplyProposal,
  onProposalApplied,
  onActiveCountChange,
  onSaved,
}: {
  user: string;
  revision: number;
  proposals: Proposal[];
  canApplyProposal?: (objectId: string) => boolean;
  onProposalApplied?: (object: KnowledgeObject) => void;
  onActiveCountChange?: (count: number) => void;
  onSaved: () => void;
}) {
  const [applyingId, setApplyingId] = useState<string | null>(null);
  const [items, setItems] = useState<SemanticCorrection[]>([]),
    [next, setNext] = useState<string | null>(null),
    [error, setError] = useState("");
  const [compose, setCompose] = useState<{
    content: CorrectionContent;
    revision?: { id: string; value: string };
  } | null>(null);
  const [review, setReview] = useState<{
    correction: SemanticCorrection;
    action: "accepted" | "rejected" | "apply";
  } | null>(null);
  const [pageCount, setPageCount] = useState(1);
  const [reload, setReload] = useState(0);
  useEffect(() => {
    let live = true;
    let pending = false;
    let queued = false;
    let controller: AbortController | null = null;
    const refresh = async () => {
      if (!live) return;
      if (pending) { queued = true; return; }
      pending = true;
      controller = new AbortController();
      const { signal } = controller;
      try {
        const values: SemanticCorrection[] = [];
        let cursor: string | null = null;
        for (let index = 0; index < pageCount; index++) {
          const page: SemanticCorrectionList = await api(
            "SemanticCorrectionList",
            "/semantic-corrections" +
              (cursor ? "?after_id=" + encodeURIComponent(cursor) : ""),
            "GET",
            undefined,
            undefined,
            signal,
          );
          values.push(...page.corrections);
          cursor = page.next_after_id;
          if (!cursor) break;
        }
        if (live && !signal.aborted) {
          setItems(values);
          setNext(cursor);
          setError("");
          setReview((open) => {
            if (!open) return open;
            const latest = values.find((item) => item.id === open.correction.id);
            return latest ? (latest.can_review ? open : null) : (cursor === null ? null : open);
          });
        }
      } catch (e) {
        if (live && !signal.aborted) setError(message(e));
      } finally {
        pending = false;
        if (live && queued) { queued = false; void refresh(); }
      }
    };
    void refresh();
    // A-02：不再按固定间隔轮询；进入页面和回到窗口时读取，保存后经reload立即刷新。
    const wake = () => { if (!document.hidden) void refresh(); };
    window.addEventListener("focus", wake);
    document.addEventListener("visibilitychange", wake);
    return () => {
      live = false;
      controller?.abort();
      window.removeEventListener("focus", wake);
      document.removeEventListener("visibilitychange", wake);
    };
  }, [user, pageCount, reload, revision]);
  const saved = () => {
    onSaved();
    setReload((v) => v + 1);
  };
  const applyProposal = async (proposal: Proposal) => {
    if (applyingId) return;
    setApplyingId(proposal.id);
    setError("");
    try {
      const updated = await api(
        "KnowledgeObject",
        "/knowledge-proposals/" + proposal.id + "/apply",
        "POST",
        {
          operation_id: crypto.randomUUID(),
          expected_version: proposal.base_version,
        },
      );
      onProposalApplied?.(updated);
      saved();
    } catch (e) {
      setError(message(e));
    } finally {
      setApplyingId(null);
    }
  };
  const activeCount = proposals.length + items.filter(c => c.state === "submitted" || c.state === "accepted").length;
  useEffect(() => {
    onActiveCountChange?.(activeCount);
  }, [activeCount, onActiveCountChange]);
  const loadMore = () => setPageCount((v) => v + 1);
  return (
    <section id="semantic-corrections" className="proposal-panel" aria-label="语义纠错协作">
      <h2>语义纠错协作</h2>
      <p className="quiet">
        我的提交与需要我处理的建议。接受后需另行核对、编辑并保存。
      </p>
      {proposals.length > 0 && (
        <details open={proposals.some((p) => canApplyProposal?.(p.object_id))}>
          <summary>我的私人草稿 · {proposals.length}</summary>
          {proposals.map((p) => (
            <article key={p.id}>
              <strong>
                <KnowledgeReference id={p.object_id} path={p.entry_id}/>
              </strong>
              <p>{p.reason}</p>
              <blockquote>{p.value}</blockquote>
              <div className="actions">
                {canApplyProposal?.(p.object_id) && (
                  <button
                    className="primary"
                    disabled={applyingId === p.id}
                    onClick={() => void applyProposal(p)}
                  >
                    {applyingId === p.id ? "保存中…" : "直接采用并保存"}
                  </button>
                )}
                <button onClick={() => setCompose({ content: p })}>
                  整理并提交给负责人
                </button>
              </div>
            </article>
          ))}
        </details>
      )}
      {items.length === 0 && (
        <p className="quiet">
          暂无已提交的建议。可从语义条目的“提出纠错”开始。
        </p>
      )}
      {items.map((c) => (
        <article key={c.id} data-correction-id={c.id}>
          <div className="actions">
            <strong>
              <KnowledgeReference id={c.object_id} path={c.entry_id}/>
            </strong>
            <span className="status-pill">{labels[c.state]}</span>
          </div>
          <p>
            提出者 {c.submitter_id}
          </p>
          <p>{c.reason}</p>
          <details>
            <summary>查看修改与依据</summary>
            <CorrectionDiff before={c.original_value} after={c.value}/>
            <ul>
              {c.evidence.map((r, i) => (
                <li key={i}>
                  <KnowledgeReference id={r.object_id} path={r.path}/>
                </li>
              ))}
            </ul>
          </details>
          {c.review_reason && (
            <p>
              处理意见 · {c.reviewer_id}：{c.review_reason}
            </p>
          )}
          {c.applied_version && (
            <div><p>已由 {c.applied_by} 核对并保存。</p><details><summary>查看正式保存内容</summary><pre className="source-body">{c.applied_value}</pre></details></div>
          )}
          <div className="actions">
            {c.can_revise && (
              <button
                onClick={() =>
                  setCompose({
                    content: c,
                    revision: { id: c.id, value: c.revision },
                  })
                }
              >
                修订建议
              </button>
            )}
            {c.can_review && c.state === "submitted" && (
              <>
                <button
                  onClick={() =>
                    setReview({ correction: c, action: "rejected" })
                  }
                >
                  驳回
                </button>
                <button
                  onClick={() =>
                    setReview({ correction: c, action: "accepted" })
                  }
                >
                  接受，待修改
                </button>
              </>
            )}
            {c.can_review && c.state === "accepted" && (
              <button
                className="primary"
                onClick={() => setReview({ correction: c, action: "apply" })}
              >
                核对并编辑保存
              </button>
            )}
          </div>
        </article>
      ))}
      {next && (
        <button onClick={() => void loadMore()}>加载更多纠错建议</button>
      )}
      {error && (
        <p role="alert" className="error">
          {error}
        </p>
      )}
      {compose && (
        <CorrectionComposer
          {...compose}
          onClose={() => setCompose(null)}
          onSaved={saved}
        />
      )}
      {review && (
        <ReviewCorrection
          {...review}
          revision={revision}
          onClose={() => setReview(null)}
          onUnavailable={(e) => {
            setReview(null);
            setError(message(e));
          }}
          onSaved={saved}
        />
      )}
    </section>
  );
}
