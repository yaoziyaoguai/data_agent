import type { Message, Tool } from '@earendil-works/pi-ai';
import { estimateTokens } from '@earendil-works/pi-coding-agent';

// 工具 parameters Schema 在进程内跨交付复用同一对象；按 parameters 缓存 JSON，避免每次交付重复序列化 62KB 静态参数定义。
const serializedParamsCache = new WeakMap<object, string>();
function serializeTools(tools: Tool[]): string {
  if (!tools.length) return '[]';
  let result = '[';
  for (let i = 0; i < tools.length; i++) {
    const tool = tools[i]!;
    let paramsJson = serializedParamsCache.get(tool.parameters);
    if (paramsJson === undefined) {
      paramsJson = JSON.stringify(tool.parameters);
      serializedParamsCache.set(tool.parameters, paramsJson);
    }
    if (i > 0) result += ',';
    const descPart = tool.description === undefined ? '' : `,"description":${JSON.stringify(tool.description)}`;
    result += `{"name":${JSON.stringify(tool.name)}${descPart},"parameters":${paramsJson}}`;
  }
  return result + ']';
}

// 固定上下文沿Pi的字符启发式估算；协议JSON的UTF-8门槛另由下面的字节预检处理。
export function estimateFixedContextTokens(
  systemPrompt: string, tools: Tool[], references: string[], input: string,
): number {
  const content = `{"systemPrompt":${JSON.stringify(systemPrompt)},"references":${JSON.stringify(references)},"input":${JSON.stringify(input)},"tools":${serializeTools(tools)}}`;
  return estimateTokens({ role: 'user', timestamp: 0, content }) + 1024;
}

// 预检只决定是否提前调用Pi原生compact；不复制SDK序列化器，也不替代provider最终字节检查。
export function estimateRequestBytes(
  systemPrompt: string, history: Message[], tools: Tool[], references: string[], input: string,
): number {
  const serialized = `{"systemPrompt":${JSON.stringify(systemPrompt)},"history":${JSON.stringify(history)},"references":${JSON.stringify(references)},"input":${JSON.stringify(input)},"tools":${serializeTools(tools)}}`;
  // 工具参数在OpenAI协议中再编码为JSON字符串；对完整内容多计一次转义并预留协议外壳。
  return Buffer.byteLength(JSON.stringify(serialized), 'utf8') + 4096;
}
