import { createHash } from "node:crypto";
import type { AgentSession, SessionEntry, SessionManager } from "@earendil-works/pi-coding-agent";
import type { AssistantMessage, ToolCall } from "@earendil-works/pi-ai";
import type {
  AssistantOutputBinding,
  DataToolOutcome,
  EvidenceTaskRef,
  RenderedAnswerBinding,
  RunEnvelope,
  TaskInput,
  ToolReceipt,
} from "../../../packages/contracts/generated/boundary.ts";
import { decodeContract } from "../../../packages/contracts/validate.ts";
import { UnregisteredToolCallError, type dataTools, type Preparation } from "../tools/data-tools.ts";
import type { taskTool } from "../tools/update-analysis-task.ts";
import type { toolResponseCapacity } from "./capacity.ts";
import type { workspaceContext } from "./workspace-context.ts";

export interface RenderedFinal {
  sdkId: string;
  display: string;
  sourceText: string;
  taskRef?: EvidenceTaskRef;
  sources: Preparation["sources"];
  first: number;
  recoveredBinding?: RenderedAnswerBinding;
}

// §4.2：已恢复Pi分支中旧结构化search回执的长游标只在模型投影中短化为rc1引用。
// 只按details.operation_id准确关联成功回执，只追加Pi原生context edit：原entry、持久回执与
// 原调用参数不变；原生压缩沿buildSessionProjection输入同一短引用。不扫正文、不改用户文字、
// 不重放原搜索；已经短化的游标和没有覆盖信息的旧回执直接跳过。
export function shortenSearchCursors(manager: SessionManager, branch: SessionEntry[]): void {
  const editedTargets = new Set(branch.flatMap(entry => entry.type === 'context_edit' ? [entry.targetId] : []));
  for (const entry of branch) {
    if (entry.type !== 'message' || entry.message.role !== 'toolResult' || entry.message.isError
      || entry.message.toolName !== 'search_knowledge' || editedTargets.has(entry.id)) continue;
    const text = entry.message.content.find(part => part.type === 'text')?.text;
    if (typeof text !== 'string') continue;
    let data: {error?: unknown; memory_retrieval?: unknown; search_coverage?: {next?: unknown}};
    try { data = JSON.parse(text); } catch { continue; }
    const operationId = (entry.message.details as {operation_id?: unknown} | undefined)?.operation_id;
    const next = data?.search_coverage?.next;
    if (typeof operationId !== 'string' || data?.error !== undefined || data?.memory_retrieval === 'excluded_by_view'
      || typeof next !== 'string' || !next || next.startsWith('rc1:')) continue;
    manager.appendContextEdit(entry.id, {content: [{type: 'text', text: JSON.stringify(
      {...data, search_coverage: {...data.search_coverage, next: 'rc1:' + operationId}})}]});
  }
}

// 接回半轮尚未写入结果的原登记工具调用；不重新规划，也不放过非法参数。
export async function recoverPendingToolCalls(params: {
  pendingCalls: ToolCall[];
  manager: SessionManager;
  session: AgentSession;
  data: ReturnType<typeof dataTools> | null;
  tool: ReturnType<typeof taskTool>;
  responseCapacity: ReturnType<typeof toolResponseCapacity>;
  signal: AbortSignal;
}): Promise<void> {
  const { pendingCalls, manager, session, data, tool, responseCapacity, signal } = params;
  for (const call of pendingCalls) {
    let receipt: DataToolOutcome | ToolReceipt;
    try {
      if (data) receipt = await data.invokeRecorded(call.name, call.id, call.arguments, session.getContextUsage()?.tokens);
      else {
        let args: TaskInput;
        try {
          if (call.name !== "update_analysis_task") throw new Error("tool_not_allowed");
          args = decodeContract<TaskInput>("TaskInput", call.arguments);
        } catch { throw new UnregisteredToolCallError(); }
        receipt = await tool.invokeRecorded(call.id, args);
      }
    } catch (error) {
      if (!(error instanceof UnregisteredToolCallError)) throw error;
      manager.appendMessage({role: "toolResult", toolCallId: call.id, toolName: call.name,
        content: [{type: "text", text: JSON.stringify({error: "invalid_tool_arguments", message: "工具名或参数不符合当前契约；本次调用未执行，请使用允许的工具和完整参数修正。"})}],
        isError: true, timestamp: Date.now()});
      continue;
    }
    // 恢复入口自行校验冻结的read参数（跨进程不可信输入）；格式化逻辑只收生成类型。
    let formatArguments: unknown = call.arguments;
    if (data && call.name === "read") {
      try {
        formatArguments = decodeContract("SkillReadInput", call.arguments);
      } catch (error) {
        manager.appendMessage({role: "toolResult", toolCallId: call.id, toolName: call.name,
          content: [{type: "text", text: error instanceof Error ? error.message : "skill_read_failed"}],
          isError: true, timestamp: Date.now()});
        continue;
      }
    }
    const formatted = data && "data" in receipt
      ? await data.formatResult(call.name, formatArguments, receipt, signal)
      : {content: [{type: "text" as const, text: JSON.stringify(receipt)}], details: receipt, isError: false};
    responseCapacity.accept(formatted, call.id);
    manager.appendMessage({role: "toolResult", toolCallId: call.id, toolName: call.name,
      content: formatted.content, details: formatted.details ? JSON.parse(JSON.stringify(formatted.details)) : undefined,
      isError: formatted.isError, timestamp: Date.now()});
  }
}

export interface ResumedAnswers {
  completedAssistant?: AssistantMessage;
  completedTask?: EvidenceTaskRef;
  completedBinding?: AssistantOutputBinding;
  renderedFinal?: RenderedFinal;
  recoveredControlReady: boolean;
}

// 仅从宿主确认leaf的当前有效投影接回答案；waiting快照本身不能证明Pi已完成调查。
export async function recoverResumedAnswers(params: {
  run: RunEnvelope;
  manager: SessionManager;
  branch: SessionEntry[];
  previousEntryIds: ReadonlySet<string>;
  data: ReturnType<typeof dataTools> | null;
  workspace: ReturnType<typeof workspaceContext> | null;
}): Promise<ResumedAnswers> {
  const { run, manager, branch, previousEntryIds, data, workspace } = params;
  let completedAssistant: AssistantMessage | undefined;
  let completedTask: EvidenceTaskRef | undefined;
  let completedBinding: AssistantOutputBinding | undefined;
  let renderedFinal: RenderedFinal | undefined;
  let recoveredControlReady = false;

  const current = manager.buildSessionProjection().entries.filter(entry => !previousEntryIds.has(entry.sourceEntry.id));
  const assistant = current.findLast(entry => entry.messages.some(message => message.role === "assistant"));
  const message = assistant?.messages.find(message => message.role === "assistant");
  if (message?.role === "assistant" && message.stopReason === "stop"
    && !message.content.some(part => part.type === "toolCall")) {
    const saved = branch.findLast(entry => entry.type === "custom" && entry.customType === "data_agent_output_binding"
      && (entry.data as {message_id?: string; recovery_chain_id?: string; output_binding?: AssistantOutputBinding} | undefined)?.message_id === run.message_id
      && (entry.data as {recovery_chain_id?: string}).recovery_chain_id === run.recovery_chain_id
      && (entry.data as {output_binding?: AssistantOutputBinding}).output_binding?.entry_id === assistant?.sourceEntry.id);
    if (saved?.type === "custom") {
      const location = saved.data as {task_ref?: unknown; output_binding: unknown};
      const binding = decodeContract<AssistantOutputBinding>("AssistantOutputBinding", location.output_binding);
      const text = message.content.filter(part => part.type === "text").map(part => part.text).join("");
      if (createHash("sha256").update(text, "utf8").digest("hex") === binding.text_sha256) {
        completedAssistant = message;
        completedTask = location.task_ref === undefined ? undefined
          : decodeContract<EvidenceTaskRef>("EvidenceTaskRef", location.task_ref);
        completedBinding = binding;
      }
    }
    // 完整渲染候选：接原binding和其指定的prepare回执完成提交，不重叫模型、不用最近一份prepare。
    const savedRendered = branch.findLast(entry => entry.type === "custom" && entry.customType === "data_agent_output_binding"
      && (entry.data as {message_id?: string; recovery_chain_id?: string} | undefined)?.message_id === run.message_id
      && (entry.data as {recovery_chain_id?: string}).recovery_chain_id === run.recovery_chain_id
      && (entry.data as {rendered_binding?: {assistant?: {entry_id?: string}}}).rendered_binding?.assistant?.entry_id === assistant?.sourceEntry.id);
    if (data && savedRendered?.type === "custom" && assistant?.sourceEntry.type === "message"
      && assistant.sourceEntry.message.role === "assistant") {
      const location = savedRendered.data as {task_ref?: unknown; rendered_binding: unknown; display?: unknown};
      const binding = decodeContract<RenderedAnswerBinding>("RenderedAnswerBinding", location.rendered_binding);
      // 恢复只看原entry的source_text/hash；applyDeliveryContext的展示投影不是原始正文。
      const sourceText = assistant.sourceEntry.message.content.filter(part => part.type === "text").map(part => part.text).join("");
      if (typeof location.display === "string" && binding.source_text === sourceText
        && createHash("sha256").update(sourceText, "utf8").digest("hex") === binding.assistant.text_sha256) {
        const prepareTool = branch.flatMap(entry => entry.type === "message" && entry.message.role === "assistant"
          ? entry.message.content.filter(part => part.type === "toolCall") : []).find(call => call.id === binding.prepared_sdk_tool_call_id);
        const prepareResult = prepareTool && branch.flatMap(entry => entry.type === "message" && entry.message.role === "toolResult"
          ? [entry.message] : []).findLast(result => result.toolCallId === prepareTool.id);
        const restored = prepareResult?.role === "toolResult" && !prepareResult.isError && prepareResult.details
          ? data.restorePreparation(decodeContract<DataToolOutcome>("DataToolOutcome", prepareResult.details), binding.prepared_sdk_tool_call_id)
          : undefined;
        completedAssistant = message;
        completedTask = location.task_ref === undefined ? undefined
          : decodeContract<EvidenceTaskRef>("EvidenceTaskRef", location.task_ref);
        renderedFinal = {sdkId: binding.prepared_sdk_tool_call_id, display: location.display, sourceText,
          taskRef: completedTask, sources: restored?.sources ?? [], first: Number(binding.first_chunk_seq),
          recoveredBinding: binding};
      }
    }
    recoveredControlReady = message.content.filter(part => part.type === "text").map(part => part.text).join("") === workspace?.control()?.text;
  }
  const lastTool = current.flatMap(entry => entry.messages).findLast(message => message.role === "toolResult");
  // 后续工具/错误使原候选失效；只恢复最后已消费的成功答案，pending调用仍走上面的原操作接回。
  if (data && lastTool?.role === "toolResult" && !lastTool.isError && lastTool.toolName === "present_analysis_answer"
    && (!message || (message.role === "assistant" && !["error", "aborted", "length"].includes(message.stopReason)))) {
    const call = branch.flatMap(entry => entry.type === "message" && entry.message.role === "assistant"
      ? entry.message.content.filter(part => part.type === "toolCall") : []).findLast(call => call.id === lastTool.toolCallId);
    if (call && lastTool.details) await data.restoreAnswer(call.id, call.arguments,
      decodeContract<DataToolOutcome>("DataToolOutcome", lastTool.details));
  }
  // 尚无完整正文时接回原已登记成功的prepare；普通读取/保存不清准备表，有效性由任务/条件核验承担。
  if (data && !renderedFinal) {
    const prepareTool = current.flatMap(entry => entry.messages).findLast(tool =>
      tool.role === "toolResult" && !tool.isError && tool.toolName === "prepare_analysis_answer");
    if (prepareTool?.role === "toolResult" && prepareTool.details)
      data.restorePreparation(decodeContract<DataToolOutcome>("DataToolOutcome", prepareTool.details), prepareTool.toolCallId);
  }
  return { completedAssistant, completedTask, completedBinding, renderedFinal, recoveredControlReady };
}
