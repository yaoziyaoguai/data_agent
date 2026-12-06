import type { ModelRuntime } from "@earendil-works/pi-coding-agent";
import type { Api, Model, TranscriptContext } from "@earendil-works/pi-ai";
import type { RunEnvelope } from "../../../packages/contracts/generated/boundary.ts";
import type { RustTransport } from "../transport/client.ts";

// 按当前运行模式懒加载模型适配模块，避免 Bridge 启动时同步解析所有供应商与本地模拟代码。
export async function setupDeliveryModel(
  runtime: ModelRuntime,
  transport: RustTransport,
  run: RunEnvelope,
  signal: AbortSignal,
  checkContext: (context?: TranscriptContext) => void,
): Promise<Model<Api>> {
  let model: Model<Api> | undefined;
  if (run.model_profile?.configured_model) {
    const { configuredModel } = await import("../provider/configured.ts");
    model = await configuredModel(runtime, transport, run.model_profile, signal, checkContext);
  } else if (run.model_profile) {
    const { guardedDeepSeekStream, connectionFromEnvironment } = await import("../provider/deepseek.ts");
    const connection = connectionFromEnvironment();
    const catalog = runtime.getModel("deepseek", run.model_profile.model_id);
    if (!catalog) throw new Error("provider_model_unavailable");
    runtime.registerProvider("controlled_deepseek", {
      api: "openai-completions",
      apiKey: connection.apiKey,
      baseUrl: connection.baseUrl,
      streamSimple: guardedDeepSeekStream(
        transport,
        run.model_profile,
        connection,
        signal,
        checkContext,
      ),
      models: [
        {
          ...catalog,
          baseUrl: connection.baseUrl,
          input: ["text"],
          compat: { ...catalog.compat, supportsStrictMode: false },
          maxTokens: run.model_profile.output_limit,
          // 实际模型窗口保留；本地字节门槛通过Pi原生压缩衔接。
          contextWindow:
            run.model_profile.toolset === "data"
              ? (run.model_profile.context_window ?? run.model_profile.input_limit)
              : catalog.contextWindow,
        },
      ],
    });
    model = runtime.getModel("controlled_deepseek", run.model_profile.model_id);
  } else {
    const delayMs = Number(process.env.DATA_AGENT_MOCK_DELAY_MS ?? 0);
    if (!Number.isInteger(delayMs) || delayMs < 0 || delayMs > 5000)
      throw new Error("invalid mock delay");
    const { mockStream } = await import("../provider/mock.ts");
    runtime.registerProvider("local_mock", {
      api: "openai-completions",
      apiKey: "synthetic-local-unused",
      baseUrl: "http://127.0.0.1",
      streamSimple: mockStream(transport, delayMs, checkContext),
      models: [
        {
          id: "task_demo",
          name: "本地模拟模型",
          api: "openai-completions",
          reasoning: false,
          input: ["text"],
          cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
          contextWindow: 32000,
          maxTokens: 2000,
        },
      ],
    });
    model = runtime.getModel("local_mock", "task_demo");
  }
  if (!model) throw new Error("mock model unavailable");
  return model;
}
