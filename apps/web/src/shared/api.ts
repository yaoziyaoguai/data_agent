/// <reference types="vite/client" />
import { decodeContract } from "../../../../packages/contracts/validate.ts";
import type { ContractTypes } from "../../../../packages/contracts/generated/names.ts";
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
  const text = await response.text();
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
