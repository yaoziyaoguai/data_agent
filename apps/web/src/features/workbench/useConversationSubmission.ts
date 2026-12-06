import { useCallback, useEffect, useLayoutEffect, useRef, useState, type RefObject } from "react";
import type { ModelSelection } from "../../../../../packages/contracts/generated/boundary.ts";
import { decodeContract } from "../../../../../packages/contracts/validate.ts";
import { api, ApiError } from "../../shared/api.ts";
import { preloadMarkdownRenderer } from "../../shared/MarkdownContent.tsx";
import {
  clearPendingSubmission,
  conversationStorageKey,
  draftStorageKey,
  pendingSubmissionKey,
  readPendingSubmission,
  settleSubmission,
  storePendingSubmission,
  writeDraft,
  type PendingSubmission,
} from "./conversation-storage.ts";

export function useConversationSubmission({
  space,
  user,
  cid,
  setCid,
  modelSelection,
  modelReady,
  afterMessageSaved,
  refreshHistory,
  textareaRef,
  setError,
}: {
  space: string;
  user: string;
  cid: string | null;
  setCid: (next: string | null) => void;
  modelSelection: ModelSelection | null;
  modelReady: boolean;
  afterMessageSaved: () => void;
  refreshHistory: () => Promise<void>;
  textareaRef: RefObject<HTMLTextAreaElement | null>;
  setError: (message: string) => void;
}) {
  const [text, setText] = useState(() =>
    localStorage.getItem(draftStorageKey(space, user, cid)) ?? "",
  );
  const [sending, setSending] = useState(false);
  const [pending, setPending] = useState<PendingSubmission | null>(null);
  const [pendingError, setPendingError] = useState("");
  const [unavailableSubmissionDraft, setUnavailableSubmissionDraft] = useState<string | null>(null);
  const sendingRef = useRef(false);
  const mounted = useRef(true);
  const viewGeneration = useRef(0);
  const activeConversation = useRef(cid);
  if (activeConversation.current !== cid) {
    activeConversation.current = cid;
    viewGeneration.current += 1;
  }

  const draftKey = useCallback((id: string | null) => draftStorageKey(space, user, id), [space, user]);
  const changeText = useCallback((value: string) => {
    setText(value);
    writeDraft(space, user, activeConversation.current, value);
  }, [space, user]);

  useLayoutEffect(() => {
    const input = textareaRef.current;
    if (!input) return;
    input.style.height = "0px";
    input.style.height = Math.min(160, Math.max(52, input.scrollHeight)) + "px";
  }, [text, textareaRef]);

  useEffect(() => {
    mounted.current = true;
    const restore = () => {
      try { setPending(readPendingSubmission(space, user)); setPendingError(""); }
      catch { setPendingError("待确认消息的本地记录无法读取。请保留当前草稿后重新打开页面。"); }
    };
    restore();
    const changed = (event: StorageEvent) => { if (event.key === pendingSubmissionKey(space, user)) restore(); };
    window.addEventListener("storage", changed);
    return () => { mounted.current = false; window.removeEventListener("storage", changed); };
  }, [space, user]);

  useEffect(() => {
    if (localStorage.getItem(conversationStorageKey(space, user))) return;
    const legacy = localStorage.getItem("data-agent.conversation." + user);
    if (!legacy) return;
    let current = true;
    const generation = viewGeneration.current;
    // 旧键没有空间信息，只有服务端确认可读的会话和关联草稿才迁移。
    void api("Snapshot", "/conversations/" + legacy + "/snapshot").then(() => {
      if (!current) return;
      const oldDraft = "data-agent.draft." + user + "." + legacy;
      const destination = draftKey(legacy);
      if (localStorage.getItem(destination) === null && localStorage.getItem(oldDraft) !== null) {
        writeDraft(space, user, legacy, localStorage.getItem(oldDraft) ?? "");
      }
      if (viewGeneration.current === generation && !activeConversation.current && !localStorage.getItem(draftKey(null))) setCid(legacy);
      localStorage.removeItem(oldDraft);
      if (localStorage.getItem("data-agent.conversation." + user) === legacy) localStorage.removeItem("data-agent.conversation." + user);
    }).catch(() => {});
    return () => { current = false; };
  }, [draftKey, setCid, space, user]);

  useEffect(() => {
    setText(localStorage.getItem(draftKey(cid)) ?? "");
    if (cid) localStorage.setItem(conversationStorageKey(space, user), cid);
    else localStorage.removeItem(conversationStorageKey(space, user));
  }, [cid, draftKey, space, user]);

  const sendPending = useCallback(async (submission: PendingSubmission) => {
    if (sendingRef.current) return;
    sendingRef.current = true;
    setSending(true);
    setError("");
    // 发起新提问时立即后台预热 Markdown 渲染器，确保首条流式回答到达时同步渲染。
    void preloadMarkdownRenderer();
    const generation = viewGeneration.current;
    let messageAttempted = false;
    try {
      const identity = await api("Identity", "/session");
      if (identity.user_id !== submission.user || identity.space_id !== submission.space) {
        throw new Error("登录身份已变化，请重新进入原账号和空间后重试；原消息与草稿仍保留。");
      }
      let conversation = submission.conversation_id;
      if (!conversation) {
        conversation = (
          await api("ConversationReceipt", "/conversations", "POST", {
            operation_id: submission.creation_operation_id,
          })
        ).conversation_id;
        submission = { ...submission, conversation_id: conversation };
        if (readPendingSubmission(space, user)?.input.client_message_id !== submission.input.client_message_id) return;
        storePendingSubmission(submission);
        if (mounted.current) setPending(submission);
      }
      if (!mounted.current) return;
      messageAttempted = true;
      await api(
        "MessageReceipt",
        "/conversations/" + conversation + "/messages",
        "POST",
        submission.input,
      );
      const nextDraft = settleSubmission(submission, conversation);
      if (!mounted.current) return;
      setPending(readPendingSubmission(space, user));
      if (viewGeneration.current === generation && activeConversation.current === submission.origin_conversation_id) {
        if (activeConversation.current === conversation) afterMessageSaved();
        if (!submission.origin_conversation_id) setCid(conversation);
        setText(nextDraft);
      }
      void refreshHistory().catch(() => { if (mounted.current) setError("消息已保存，暂时无法更新会话列表。"); });
    } catch (e) {
      // 参数或模型明确被拒绝时事务未保存消息；网络错误和未知回执仍沿原操作身份。
      const rejected = messageAttempted && e instanceof ApiError
        && (e.code === "invalid_input" || e.code === "model_unavailable");
      const unavailable = messageAttempted && e instanceof ApiError && e.code === "not_available";
      if (rejected || unavailable) clearPendingSubmission(submission);
      if (mounted.current) {
        setPending(readPendingSubmission(space, user));
        if (unavailable) {
          // 不可读不等于未保存；原草稿只供查看，不转入新对话或自动重发执行意图。
          setUnavailableSubmissionDraft(localStorage.getItem(draftKey(submission.origin_conversation_id)) ?? "");
        }
        if (viewGeneration.current === generation) setError(unavailable ? "" : rejected
          ? "消息内容或当前模型设置未被接受，尚未保存。草稿已保留，请修改内容或重新选择模型后发送。"
          : e instanceof Error && e.message.startsWith("登录身份已变化") ? e.message
          : "消息的保存回执尚未确认。请重试原消息，正在编辑的草稿会保留。");
      }
    } finally {
      sendingRef.current = false;
      if (mounted.current) setSending(false);
    }
  }, [afterMessageSaved, draftKey, refreshHistory, setCid, setError, space, user]);

  const submit = useCallback(async () => {
    if (!text.trim() || sendingRef.current || !modelReady || pendingError) return;
    try {
      const existing = readPendingSubmission(space, user);
      if (existing) { setPending(existing); return; }
      const currentCid = activeConversation.current;
      const submission: PendingSubmission = {
        schema_version: 1, space, user, origin_conversation_id: currentCid, conversation_id: currentCid,
        creation_operation_id: crypto.randomUUID(),
        input: { client_message_id: crypto.randomUUID(), text: text.trim(), ...(modelSelection ? { model_selection: modelSelection } : {}) },
        draft_text: text, draft_revision: localStorage.getItem(draftKey(currentCid) + ".revision") ?? "",
      };
      try { decodeContract("MessageInput", submission.input); }
      catch {
        setError("消息内容或模型设置不符合要求，请缩短内容或重新选择模型后发送。草稿已保留。");
        return;
      }
      storePendingSubmission(submission);
      setPending(submission);
      await sendPending(submission);
    } catch (e) { setError(e instanceof Error ? e.message : "无法保存待发送消息，请保留当前草稿。"); }
  }, [draftKey, modelReady, modelSelection, pendingError, sendPending, setError, space, text, user]);

  const startNewConversation = useCallback(() => {
    setCid(null);
    setText(localStorage.getItem(draftKey(null)) ?? "");
    textareaRef.current?.focus();
  }, [draftKey, setCid, textareaRef]);

  return {
    text,
    changeText,
    sending,
    pending,
    pendingError,
    unavailableSubmissionDraft,
    setUnavailableSubmissionDraft,
    sendPending,
    submit,
    startNewConversation,
  };
}
