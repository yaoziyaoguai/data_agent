import { validateContract, decodeContract } from '../../../packages/contracts/validate.ts';
import type { RunEnvelope, AppError } from '../../../packages/contracts/generated/boundary.ts';
import type { ContractTypes } from '../../../packages/contracts/generated/names.ts';
import { createHash } from 'node:crypto';
import { Agent, request as undiciRequest } from 'undici';

// 本地 API 内部通道直连（绕过代理），使用 undici 持久连接池复用 HTTP/1.1 Keep-Alive（pipelining=1 表示单连接串行复用，非流水线）。
const hostDispatcher = new Agent({
  headersTimeout: 750_000,
  bodyTimeout: 750_000,
  keepAliveTimeout: 60_000,
  keepAliveMaxTimeout: 120_000,
  connections: 16,
  pipelining: 1,
  connect: { autoSelectFamily: false },
});

const nativeFetch = globalThis.fetch;

const NETWORK_ERROR_CODES = new Set([
  'ECONNREFUSED', 'ECONNRESET', 'EPIPE', 'ETIMEDOUT', 'ENOTFOUND', 'EHOSTUNREACH', 'ENETUNREACH', 'EAI_AGAIN',
]);

function isNetworkError(error: unknown): boolean {
  if (error instanceof TypeError) return true;
  if (!(error instanceof Error)) return false;
  const code = (error as NodeJS.ErrnoException).code;
  return typeof code === 'string' && (code.startsWith('UND_ERR_') || NETWORK_ERROR_CODES.has(code));
}

const responses = {
  '/internal/tool-calls':'OperationReceipt', '/internal/data/tool-calls':'OperationReceipt','/internal/data/tools':'DataToolOutcome', '/internal/tools':'ToolOutcome',
  '/internal/data/tool-rejections':'DataToolOutcome',
  '/internal/outputs':'OutputReceipt','/internal/finish':'FinishReceipt',
  '/internal/model/connection':'ModelConnection','/internal/model/reserve':'ModelCallReceipt','/internal/model/send':'ModelCallReceipt','/internal/model/finalize':'ModelCallReceipt',
  '/internal/model/issue':'ModelReceipt','/internal/model/settle':'ModelReceipt',
  '/internal/checkpoints/read':'Checkpoint',
  '/internal/context/refresh':'WorkspaceContext',
} as const satisfies Record<string, keyof ContractTypes>;

// 私有符号只携受控HTTP元信息，保留原异常类型/原消息供已有工具和取消语义使用。
interface RustRequestFailure {
  path: keyof typeof responses;
  status: number | null;
  elapsedMs: number;
  reason: AppError['code'] | 'timeout' | 'network' | 'invalid_response' | 'other';
}
const requestFailure = Symbol('rust_request_failure');
export function rustRequestFailure(error: unknown): RustRequestFailure | undefined {
  return error instanceof Error ? (error as Error & {[requestFailure]?: RustRequestFailure})[requestFailure] : undefined;
}

export class RustTransport {
  readonly run:RunEnvelope;
  private readonly apiUrl:string;
  private readonly authHeader:string;
  constructor(run:RunEnvelope,apiUrl:string,token:string) {this.run=run;this.apiUrl=apiUrl;this.authHeader='Bearer '+token;}
  async post<Path extends keyof typeof responses>(path: Path, name: string, input: unknown, expectedFingerprint?:string): Promise<ContractTypes[(typeof responses)[Path]]> {
    validateContract(name, input);
    const started = Date.now();
    let status: number | null = null;
    let reason: RustRequestFailure['reason'] = 'other';
    try {
      const url = this.apiUrl + path;
      const body = JSON.stringify(input);
      const signal = AbortSignal.timeout(path === '/internal/data/tools' ? 735_000 : 10_000);
      const headers = { 'content-type': 'application/json', authorization: this.authHeader };
      let ok: boolean;
      let text: string;
      if (globalThis.fetch === nativeFetch) {
        const res = await undiciRequest(url, {
          method: 'POST', headers, body, signal, dispatcher: hostDispatcher,
        });
        status = res.statusCode;
        ok = status >= 200 && status < 300;
        text = await res.body.text();
      } else {
        const response = await fetch(url, {
          method: 'POST', headers, body, signal, dispatcher: hostDispatcher,
        } as RequestInit & { dispatcher: Agent });
        status = response.status;
        ok = response.ok;
        text = await response.text();
      }
      reason = 'invalid_response';
      if (!ok) {
        const error = decodeContract<AppError>('AppError', JSON.parse(text));
        reason = error.code;
        throw new Error(error.code);
      }
      if(expectedFingerprint&&createHash('sha256').update(text).digest('hex')!==expectedFingerprint){reason='checkpoint_conflict';throw new Error('checkpoint_conflict');}
      const value:unknown = JSON.parse(text);
      return decodeContract<ContractTypes[(typeof responses)[Path]]>(responses[path], value);
    } catch (error) {
      if (error instanceof Error && error.name === 'TimeoutError') reason = 'timeout';
      else if (isNetworkError(error)) reason = 'network';
      if (error instanceof Error) Object.defineProperty(error, requestFailure, {
        value: {path, status, elapsedMs: Date.now() - started, reason},
      });
      throw error;
    }
  }
  binding() { return { run_id: this.run.run_id, lease_epoch: this.run.lease_epoch }; }
}
