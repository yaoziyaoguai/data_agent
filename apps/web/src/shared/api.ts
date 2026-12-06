/// <reference types="vite/client" />
import type { ContractTypes } from "../../../../packages/contracts/generated/names.ts";

type ContractValidatorModule = typeof import("../../../../packages/contracts/validate.ts");
let validatorModulePromise: Promise<ContractValidatorModule> | null = null;

// 与首个接口请求并行加载校验器与裁剪后的契约定义，避免阻塞入口首屏解析，同时不弱化任何运行时校验。
export function preloadContractValidator(): Promise<ContractValidatorModule> {
  if (!validatorModulePromise) {
    validatorModulePromise = import("../../../../packages/contracts/validate.ts").catch(error => {
      validatorModulePromise = null;
      throw error;
    });
  }
  return validatorModulePromise;
}

export class ApiError extends Error {
  readonly code: string;
  readonly serverMessage: string;
  readonly requestId: string;
  readonly retryable: boolean;
  constructor(value: ContractTypes["AppError"]) {
    super(value.code); // 现有机器码分支保持兼容，面向用户的说明由具体操作提供。
    this.name = "ApiError";
    this.code = value.code;
    this.serverMessage = value.message;
    this.requestId = value.request_id;
    this.retryable = value.retryable;
  }
}

export async function api<N extends keyof ContractTypes>(
  schema: N,
  path: string,
  method = "GET",
  body?: unknown,
  token?: string,
  signal?: AbortSignal,
): Promise<ContractTypes[N]> {
  const validatorPromise = preloadContractValidator();
  const response = await fetch("/api" + path, {
    method,
    credentials: "same-origin",
    signal,
    headers: {
      "content-type": "application/json",
      ...(token ? { authorization: "Bearer " + token } : {}),
    },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const [text, { decodeContract }] = await Promise.all([response.text(), validatorPromise]);
  let value: unknown = null;
  if (text) {
    try {
      value = JSON.parse(text);
    } catch {
      throw new Error(response.ok ? "invalid_response" : "unavailable");
    }
  }
  if (!response.ok) {
    try {
      throw new ApiError(decodeContract<ContractTypes["AppError"]>("AppError", value));
    } catch (error) {
      if (error instanceof ApiError) throw error;
      throw new Error("unavailable");
    }
  }
  return decodeContract<ContractTypes[N]>(schema, value);
}

// 仅合并同一时刻在途的重复知识对象读取；请求一结束即移出，不缓存旧权限或旧版本。
const inflightKnowledgeReads = new Map<string, Promise<ContractTypes["KnowledgeObject"]>>();

export function readKnowledgeObject(id: string): Promise<ContractTypes["KnowledgeObject"]> {
  const existing = inflightKnowledgeReads.get(id);
  if (existing) return existing;
  const request = api("KnowledgeObject", "/knowledge/" + encodeURIComponent(id)).finally(() => {
    inflightKnowledgeReads.delete(id);
  });
  inflightKnowledgeReads.set(id, request);
  return request;
}
