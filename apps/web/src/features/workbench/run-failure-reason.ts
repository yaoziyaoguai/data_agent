const failureReasons: Record<string, string> = {
  model_auth_failed: "模型凭据无效或无权限，请检查模型配置中的 API Key。",
  model_quota_exhausted: "模型供应商账户额度不足。",
  model_budget_exhausted: "本次会话或试验预算已用尽。",
  budget_exhausted: "本次会话或试验预算已用尽。",
  provider_model_unavailable: "所选模型在供应商侧不可用，请检查 Model ID。",
  model_unavailable: "所选模型或关联服务已停用，请重新选择模型。",
  provider_configuration_invalid: "模型或思考档位配置与供应商协议不匹配。",
  model_input_limit: "请求内容超过模型的输入或请求体字节上限（可在模型配置中调大请求体 MiB）。",
  request_too_large: "请求内容超过模型的输入或请求体字节上限（可在模型配置中调大请求体 MiB）。",
  "request_too_large: model_input_limit": "请求内容超过模型的输入或请求体字节上限（可在模型配置中调大请求体 MiB）。",
  model_output_limit: "模型输出超过配置的最大输出上限，可在模型配置中调大最大输出 tokens。",
  model_limits_exceeded: "模型调用超出配置的输入或输出上限。",
  model_timeout: "模型响应超时，请稍后重试或调大超时配置。",
  model_network_error: "无法连接模型服务（网络或代理异常），请检查网络后重试。",
  model_service_unavailable: "模型服务暂时不可用，请稍后重试。",
  model_rate_limited: "模型请求触发限流，请稍后重试。",
  model_request_failed: "模型请求被供应商拒绝，请检查模型配置后重试。",
  model_usage_unknown: "模型未返回有效用量回执，本次调用未确认完成。",
  model_usage_invalid: "模型返回的用量数据无效，本次调用未确认完成。",
  model_finalize_unconfirmed: "本次回答未能确认定稿，请重试。",
  retry_exhausted: "模型服务连续临时失败，请稍后重试。",
  model_retry_exhausted: "模型服务连续临时失败，请稍后重试。",
  model_run_failed: "模型执行未能完成，请重试。",
  stale_context: "对话引用的表权限、知识或资产状态已变化。",
  source_unavailable: "平台权限或来源服务暂时不可达，请稍后重试。",
};

export function runFailureReason(code: unknown): string {
  return failureReasons[String(code ?? "")] ?? "";
}

export function describeConversationFocus(target: EventTarget | null): string | null {
  if (!(target instanceof HTMLElement)) return null;
  if (target.id === "question") return "#question";
  const card = target.closest<HTMLElement>(".query-card[id]");
  if (card?.id) return "#" + CSS.escape(card.id);
  if (target.classList.contains("skill-selection-trigger")) return 'button[aria-label="＋ 选用分析方法"]';
  return null;
}
