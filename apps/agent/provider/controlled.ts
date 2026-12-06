import { createHash, randomUUID } from "node:crypto";
import {
  createAssistantMessageEventStream,
  getCurrentTools,
  type Api,
  type Model,
  type SimpleStreamOptions,
  type TranscriptContext,
} from "@earendil-works/pi-ai";
import { isContextOverflow, isRetryableAssistantError } from "@earendil-works/pi-ai/compat";
import type {
  FinalizeModelCall,
  ModelProfile,
} from "../../../packages/contracts/generated/boundary.ts";
import { rustRequestFailure, RustTransport } from "../transport/client.ts";
import contractSchema from "../../../packages/contracts/schema.json" with { type: "json" };
import { sharedProviderEndpoint } from "./endpoint.ts";
import { providerUsage } from "./usage.ts";
import { effectiveOutputCap, planForProfile } from "../../../packages/contracts/capacity.ts";

// 按实际模型协议懒加载供应商 SDK，避免 Bridge 启动与本地 mock 回合加载无关协议包。
type ProviderStreamFn = (
  model: Model<Api>,
  context: TranscriptContext,
  options?: SimpleStreamOptions,
) => AsyncIterable<import("@earendil-works/pi-ai").AssistantMessageEvent>;
const providerStreamCache = new Map<ModelConnection["api"], Promise<ProviderStreamFn>>();
function loadProviderStream(api: ModelConnection["api"]): Promise<ProviderStreamFn> {
  let pending = providerStreamCache.get(api);
  if (!pending) {
    pending = (
      api === "openai-completions"
        ? import("@earendil-works/pi-ai/api/openai-completions")
        : api === "openai-responses"
          ? import("@earendil-works/pi-ai/api/openai-responses")
          : import("@earendil-works/pi-ai/api/anthropic-messages")
    ).then((mod) => mod.streamSimple as unknown as ProviderStreamFn);
    providerStreamCache.set(api, pending);
  }
  return pending;
}

// 供 Bridge 空闲预热当前配置对应的模型协议包；只触发懒加载缓存，不发起任何网络请求。
export function warmProviderStream(rawProfile: string): Promise<void> {
  const parsed = JSON.parse(rawProfile) as { configured_model?: { api?: unknown } };
  const candidate = parsed?.configured_model?.api;
  const api: ModelConnection["api"] =
    candidate === "openai-completions" || candidate === "openai-responses" || candidate === "anthropic-messages"
      ? candidate
      : "openai-completions";
  return loadProviderStream(api).then(() => undefined);
}
const dataToolNames = new Set<string>(
  contractSchema.$defs.DataToolInvocation.properties.tool_name.enum,
);
const diagnosticCodes = new Set<string>(contractSchema.$defs.AppError.properties.code.enum);
export interface ModelConnection {
  apiKey: string;
  baseUrl: string;
  protocolTest: boolean;
  api: "openai-completions" | "openai-responses" | "anthropic-messages";
  /** SDK目录已知端点输出上限；目录外型号缺省，由冻结profile与实际cap约束。 */
  endpointOutputLimit?: number;
}
// 使用SDK原生协议；HTTP层不重试，Pi会话每次重试重新领取宿主许可。
export function guardedModelStream(
  transport: RustTransport,
  profile: ModelProfile,
  connection: ModelConnection,
  runSignal: AbortSignal,
  checkCapacity?: (context: TranscriptContext) => void,
) {
  // 超时随模型修订冻结；历史profile缺字段维持90秒，新大窗口配置可达600秒。
  const timeoutMs = connection.protocolTest
    ? Number(process.env.DATA_AGENT_MODEL_TIMEOUT_MS ?? profile.request_timeout_ms ?? 90000)
    : (profile.request_timeout_ms ?? 90000);
  if (!Number.isInteger(timeoutMs) || timeoutMs < 50 || timeoutMs > 600000)
    throw new Error("provider_configuration_invalid");
  const frozenCapacity = planForProfile(profile);
  return (
    model: Model<Api>,
    context: TranscriptContext,
    options?: SimpleStreamOptions,
  ) => {
    const stream = createAssistantMessageEventStream();
    void (async () => {
      const started = Date.now();
      const call_attempt_id = randomUUID();
      let parameters_fingerprint = "";
      let reserved = false;
      let sent = false;
      let status = 0;
      let finalized = false;
      let admissionError: string | undefined;
      const usageCollector = providerUsage(connection.api);
      let rawUsage: { input_tokens: number; output_tokens: number } | undefined;
      let endpoint: ReturnType<typeof sharedProviderEndpoint> | undefined;
      let settlement: FinalizeModelCall | undefined;
      let outcome: FinalizeModelCall["outcome"];
      const phase: { current: 'payload' | 'reserve' | 'send' | 'provider'; started: number } = {
        current: 'payload', started,
      };
      const diagnosed = new Set<string>();
      const diagnose = (error: unknown, failedStage: typeof phase.current | 'finalize',
        path: string | null, elapsedMs: number) => {
        if (diagnosed.has(failedStage)) return;
        diagnosed.add(failedStage);
        const host = rustRequestFailure(error);
        const reason = host?.reason
          ?? (error instanceof Error && diagnosticCodes.has(error.message) ? error.message
          : error instanceof Error && error.name === 'TimeoutError' ? 'timeout'
          : error instanceof TypeError ? 'network' : 'other');
        console.error(JSON.stringify({
          event: 'model_dispatch_failed', stage: failedStage,
          run_id: transport.run?.run_id ?? transport.binding().run_id, call_attempt_id,
          path: host?.path ?? path,
          elapsed_ms: host?.elapsedMs ?? elapsedMs,
          reserved, sent,
          http_status: host ? host.status : failedStage === 'provider' ? status || null : null,
          reason,
        }));
      };
      const binding = () => ({
        ...transport.binding(),
        call_attempt_id,
        parameters_fingerprint,
      });
      const timeout = AbortSignal.timeout(timeoutMs);
      const signal = AbortSignal.any([
        runSignal,
        timeout,
        ...(options?.signal ? [options.signal] : []),
      ]);
      const cancelled = () => runSignal.aborted || options?.signal?.aborted;
      const errorCode = () =>
        admissionError ??
        (cancelled()
          ? "run_cancelled"
          : timeout.aborted
            ? "model_timeout"
            : status === 401 || status === 403
              ? "model_auth_failed"
              : status === 429
                ? "model_rate_limited"
                : [500, 502, 503, 504].includes(status)
                  ? "model_service_unavailable"
                  : sent && status === 0
                    ? "model_network_error"
                    : "model_request_failed");
      const retryable = (code: string) =>
        profile.toolset === "data" &&
        [
          "model_timeout",
          "model_rate_limited",
          "model_service_unavailable",
          "model_network_error",
        ].includes(code);

      async function finalize(): Promise<boolean> {
        if (!reserved || !sent || finalized) return finalized;
        // 回执丢失重送原结算，不能因重算耗时改变幂等内容。
        settlement ??= {
          ...binding(),
          usage: rawUsage
            ? { ...rawUsage, elapsed_ms: Date.now() - started }
            : null,
          ...(outcome ? { outcome } : {}),
        };
        let failure: unknown;
        const finalizeStarted = Date.now();
        for (let attempt = 0; attempt < 2; attempt++) {
          try {
            const receipt = await transport.post(
              "/internal/model/finalize",
              "FinalizeModelCall",
              settlement,
            );
            if (receipt.state !== (settlement.usage ? "settled" : "unknown"))
              throw new Error("model_finalize_invalid");
            finalized = true;
            return true;
          } catch (error) {
            // 只重送宿主幂等结算；恢复成功时不把中间丢包报告为运行失败。
            failure = error;
          }
        }
        diagnose(failure, 'finalize', '/internal/model/finalize', Date.now() - finalizeStarted);
        return false;
      }

      const fetchWithPermit: typeof fetch = async (input, init) => {
        const url = new URL(
          input instanceof Request ? input.url : String(input),
        );
        const base = new URL(connection.baseUrl);
        if (
          url.origin !== base.origin ||
          url.pathname !==
            base.pathname.replace(/\/$/, "") +
              (connection.api === "openai-completions"
                ? "/chat/completions"
                : connection.api === "openai-responses"
                  ? "/responses"
                  : "/v1/messages") ||
          (url.search &&
            !(
              connection.api === "anthropic-messages" &&
              url.search === "?beta=true"
            )) ||
          sent
        )
          throw new Error("provider_transport_rejected");
        const body =
          typeof init?.body === "string"
            ? init.body
            : input instanceof Request
              ? await input.clone().text()
              : "";
        // 先对原始紧凑 JSON 做一次 SHA-256，命中则省去全量 JSON.parse + JSON.stringify；仅格式不同时再规范化校验。
        let actual = createHash("sha256").update(body).digest("hex");
        if (actual !== parameters_fingerprint) {
          actual = createHash("sha256")
            .update(JSON.stringify(JSON.parse(body)))
            .digest("hex");
        }
        if (actual !== parameters_fingerprint)
          throw new Error("provider_parameters_changed");
        phase.current = 'send';
        phase.started = Date.now();
        try {
          const permission = await transport.post(
            "/internal/model/send",
            "SendModelCall",
            binding(),
          );
          if (!permission.send_allowed) throw new Error("model_receipt_unknown");
        } catch (error) {
          diagnose(error, phase.current, '/internal/model/send', Date.now() - phase.started);
          if (error instanceof Error && error.message === "stale_context")
            admissionError = error.message;
          throw error;
        }
        sent = true;
        phase.current = 'provider';
        phase.started = Date.now();
        try {
          const response = await endpoint!.fetch(input, {
            ...init,
            signal,
            redirect: "error",
          });
          status = response.status;
          return response;
        } catch (error) {
          diagnose(error, phase.current, connection.api === 'openai-responses' ? '/responses'
            : connection.api === 'openai-completions' ? '/chat/completions' : '/v1/messages', Date.now() - phase.started);
          throw error;
        }
      };

      try {
        checkCapacity?.(context);
        endpoint = sharedProviderEndpoint(
          connection.baseUrl,
          connection.protocolTest,
        );
        // 实际输出cap=min(SDK本次maxTokens, 冻结输出上限, 已知端点上限)；SDK未给才用profile上限。
        const outputCap = effectiveOutputCap(
          profile.output_limit,
          options?.maxTokens,
          connection.endpointOutputLimit,
        );
        const streamOptions: SimpleStreamOptions = {
          ...options,
          apiKey: connection.apiKey,
          maxTokens: outputCap,
          // 尊重调用方（含Pi摘要）的reasoning选择，不擅自覆盖或关闭。
          reasoning:
            options ? options.reasoning :
            (profile.thinking_level && profile.thinking_level !== "off"
              ? profile.thinking_level
              : undefined),
          maxRetries: 0,
          timeoutMs,
          signal,
          fetch: fetchWithPermit,
          onProviderStreamEvent: (chunk) => {
            usageCollector.accept(chunk);
            rawUsage = usageCollector.read();
          },
          onPayload: async (value) => {
            if (!value || typeof value !== "object")
              throw new Error("provider_payload_invalid");
            // 仅浅拷贝顶层字段（Anthropic 旧分支再浅拷贝目标 tool），避免每次模型调用深克隆整份会话与工具定义。
            const payload = { ...(value as Record<string, unknown>) } as Record<string, unknown> & {
              tools?: unknown;
              input?: unknown;
              messages?: unknown;
              max_output_tokens?: unknown;
              max_tokens?: unknown;
              max_completion_tokens?: unknown;
              thinking?: { type?: unknown; budget_tokens?: unknown };
            };
            // 仅旧启动配置沿用历史DeepSeek参数，新配置使用Pi原生协议能力。
            if (!profile.configured_model)
              Object.assign(payload, {
                model: profile.model_id,
                thinking: {
                  type:
                    streamOptions.reasoning
                      ? "enabled"
                      : "disabled",
                },
                stream_options: { include_usage: true },
              });
            if (connection.api === 'anthropic-messages' && profile.toolset === 'data') {
              const task = getCurrentTools(context.messages).find(tool => tool.name === 'update_analysis_task');
              const taskParams = task?.parameters as Record<string, unknown> | undefined;
              // 兼容缺少根properties的旧组合Schema；已有根properties时由Pi原生非strict投影。
              const branches = !taskParams?.properties
                ? (taskParams?.allOf as {type?: string; properties?: Record<string, unknown>; required?: string[]}[] | undefined)
                : undefined;
              if (branches) {
                const fields = branches[0], required = branches.at(-1)?.required;
                if (![2, 3].includes(branches.length) || fields?.type !== 'object' || !fields.properties?.action || !required)
                  throw new Error('provider_payload_invalid');
                if (Array.isArray(payload.tools)) {
                  const taskIdx = payload.tools.findIndex((tool: {name?: string}) => tool?.name === 'update_analysis_task');
                  if (taskIdx >= 0) {
                    const clonedTools = [...payload.tools];
                    clonedTools[taskIdx] = { ...(clonedTools[taskIdx] as Record<string, unknown>), input_schema: {type: 'object', properties: fields.properties, required} };
                    payload.tools = clonedTools;
                  }
                }
              }
            }
            const requestedOutputCap =
              connection.api === "openai-responses"
                ? payload.max_output_tokens
                : (payload.max_tokens ?? payload.max_completion_tokens);
            const thinkingBudget = payload.thinking?.budget_tokens;
            if (
              typeof requestedOutputCap !== "number" ||
              !Number.isInteger(requestedOutputCap) ||
              requestedOutputCap < 1 ||
              requestedOutputCap > outputCap ||
              (payload.thinking?.type === "enabled" &&
                connection.api === "anthropic-messages" &&
                (typeof thinkingBudget !== "number" ||
                  !Number.isInteger(thinkingBudget) ||
                  thinkingBudget < 1024 ||
                  thinkingBudget >= requestedOutputCap))
            )
              throw new Error("model_output_limit");
            const messages =
              connection.api === "openai-responses"
                ? payload.input
                : payload.messages;
            const additionalToolLists =
              connection.api === "openai-responses" && Array.isArray(messages)
                ? messages
                    .filter(
                      (item: { type?: unknown }) =>
                        item && typeof item === "object" && item.type === "additional_tools",
                    )
                    .map((item: { tools?: unknown }) => item.tools)
                : [];
            if (
              !Array.isArray(messages) ||
              (profile.toolset !== "data" && messages.length > 8) ||
              (payload.tools !== undefined && !Array.isArray(payload.tools)) ||
              additionalToolLists.some((list) => !Array.isArray(list)) ||
              (profile.toolset !== "data" &&
                (Array.isArray(payload.tools) ? payload.tools.length : 0) +
                  additionalToolLists.reduce<number>(
                    (sum, list) => sum + (Array.isArray(list) ? list.length : 0),
                    0,
                  ) !==
                  1)
            )
              throw new Error("provider_payload_invalid");
            const toolLists: unknown[][] = [
              ...(Array.isArray(payload.tools) ? [payload.tools] : []),
              ...(additionalToolLists as unknown[][]),
            ];
            if (profile.toolset === "data" && toolLists.length > 0) {
              for (const list of toolLists) {
                const names = list.map(
                  (tool: unknown) => {
                    const entry = tool as { name?: unknown; function?: { name?: unknown } } | null;
                    return connection.api === "openai-completions"
                      ? entry?.function?.name
                      : entry?.name;
                  },
                );
                if (
                  names.length > dataToolNames.size ||
                  new Set(names).size !== names.length ||
                  names.some(
                    (name: unknown) =>
                      typeof name !== "string" || !dataToolNames.has(name),
                  )
                )
                  throw new Error("provider_payload_invalid");
              }
            }
            // 整份协议载荷仅序列化一次，复用其字符串做字节上限、估算 token 与 SHA-256 指纹。
            const serializedPayload = JSON.stringify(payload);
            if (
              Buffer.byteLength(serializedPayload, "utf8") >
              (profile.payload_bytes_limit ?? 2048)
            ) {
              throw new Error(
                profile.toolset === "data"
                  ? "request_too_large: model_input_limit"
                  : "model_input_limit",
              );
            }
            if (typeof frozenCapacity === "string")
              throw new Error("model_input_limit");
            if (frozenCapacity) {
              // 使用完整协议投影的字符估算（不是精确分词）；工具、临时上下文和转义均在其中。
              // 正常请求在预留线前交Pi原生compact-and-retry；摘要本身仍受I与C约束。
              const estimatedInput = Math.ceil(serializedPayload.length / 4);
              const inputCap = getCurrentTools(context.messages).length > 0
                ? frozenCapacity.trigger
                : Math.min(profile.input_limit, frozenCapacity.contextWindow - requestedOutputCap);
              if (estimatedInput > inputCap)
                throw new Error("request_too_large: model_input_limit");
            }
            parameters_fingerprint = createHash("sha256")
              .update(serializedPayload)
              .digest("hex");
            phase.current = 'reserve';
            phase.started = Date.now();
            try {
              await transport.post(
                "/internal/model/reserve",
                "ReserveModelCall",
                {
                  ...binding(),
                  input_tokens_upper: profile.input_limit,
                  // 按三层调用上界保守预留；SDK可能进一步收紧wire cap，结算仍按本次真实usage。
                  output_tokens_max: outputCap,
                },
              );
            } catch (error) {
              diagnose(error, phase.current, '/internal/model/reserve', Date.now() - phase.started);
              if (
                error instanceof Error &&
                error.message === "budget_exhausted"
              )
                admissionError = "model_budget_exhausted";
              else if (
                error instanceof Error &&
                [
                  "model_retry_exhausted",
                  "model_unavailable",
                  "stale_context",
                ].includes(error.message)
              )
                admissionError = error.message;
              throw error;
            }
            reserved = true;
            phase.current = 'payload';
            phase.started = Date.now();
            return payload;
          },
        };
        const streamProvider = await loadProviderStream(connection.api);
        const upstream = streamProvider(model, context, streamOptions);
        for await (const event of upstream) {
          if (event.type === "done") {
            if (!rawUsage) throw new Error("model_usage_unknown");
            const usage = event.message.usage;
            const input = usage.input + usage.cacheRead + usage.cacheWrite;
            if (
              input !== rawUsage.input_tokens ||
              usage.output !== rawUsage.output_tokens
            )
              throw new Error("model_usage_invalid");
            outcome =
              input > profile.input_limit || usage.output > profile.output_limit
                ? "permanent_error"
                : "success";
            if (!(await finalize()))
              throw new Error("model_finalize_unconfirmed");
            if (
              input > profile.input_limit ||
              usage.output > profile.output_limit
            )
              throw new Error("model_limits_exceeded");
            stream.push(event);
          } else if (event.type === "error") {
            let code = isContextOverflow(event.error, model.contextWindow)
              ? "request_too_large: model_input_limit"
              : event.error.errorMessage === "model_input_limit"
                ? "model_input_limit"
                : event.error.errorMessage === "model_output_limit"
                  ? "model_output_limit"
                  : errorCode();
            // 429中的账户额度/billing拒绝不能伪装成临时限流；原始错误仅用于SDK分类，不外传。
            if (
              status === 429 &&
              !isRetryableAssistantError({
                ...event.error,
                stopReason: "error",
              })
            )
              code = "model_quota_exhausted";
            if (
              code === "model_request_failed" &&
              sent &&
              status === 200 &&
              !rawUsage &&
              isRetryableAssistantError({ ...event.error, stopReason: "error" })
            )
              code = "model_network_error";
            if (retryable(code) && rawUsage) code = "model_usage_unknown";
            diagnose(new Error(code), phase.current, phase.current === 'provider'
              ? connection.api === 'openai-responses' ? '/responses'
                : connection.api === 'openai-completions' ? '/chat/completions' : '/v1/messages'
              : null, Date.now() - phase.started);
            const canRetry = retryable(code) && !rawUsage;
            // 取消也可能来自进程交接；只终止当前调用，不把原请求熔断。
            outcome = cancelled()
              ? undefined
              : canRetry || (code === "request_too_large: model_input_limit" && !rawUsage)
                ? "transient_error"
                : "permanent_error";
            if (reserved && sent && !(await finalize()))
              code = "model_finalize_unconfirmed";
            // Pi用固定错误码识别临时故障；主动取消与未知结算不得触发原生重试。
            event.error.errorMessage = code;
            event.error.stopReason = cancelled() ? "aborted" : "error";
            event.reason = cancelled() ? "aborted" : "error";
            stream.push(event);
          } else {
            stream.push(event);
          }
        }
      } catch (error) {
        diagnose(error, error instanceof Error && error.message === 'model_finalize_unconfirmed' ? 'finalize' : phase.current,
          phase.current === 'provider'
          ? connection.api === 'openai-responses' ? '/responses'
            : connection.api === 'openai-completions' ? '/chat/completions' : '/v1/messages'
          : null, Date.now() - phase.started);
        if (!cancelled()) outcome ??= "permanent_error";
        await finalize();
        const reason = cancelled() ? ("aborted" as const) : ("error" as const);
        const safeCodes = [
          "model_usage_unknown",
          "model_usage_invalid",
          "model_input_limit",
          "model_output_limit",
          "model_limits_exceeded",
          "model_finalize_unconfirmed",
          "request_too_large: model_input_limit",
        ];
        const message = {
          role: "assistant" as const,
          content: [],
          api: model.api,
          provider: model.provider,
          model: model.id,
          stopReason: reason,
          timestamp: Date.now(),
          errorMessage:
            error instanceof Error && safeCodes.includes(error.message)
              ? error.message
              : errorCode(),
          usage: {
            input: 0,
            output: 0,
            cacheRead: 0,
            cacheWrite: 0,
            totalTokens: 0,
            cost: {
              input: 0,
              output: 0,
              cacheRead: 0,
              cacheWrite: 0,
              total: 0,
            },
          },
        };
        stream.push({ type: "error", reason, error: message });
      } finally {
        await finalize();
        stream.end();
        await endpoint?.close();
      }
    })();
    return stream;
  };
}
