import type { KnowledgeObject } from "../../../../../packages/contracts/generated/boundary.ts";

// 内容、负责人和分析偏好分别更新，旧目录或迟到响应不能覆盖已收到的新版本与新权限。
export function currentObject(previous: KnowledgeObject | undefined, incoming: KnowledgeObject): KnowledgeObject {
  if (!previous) return incoming;
  const oldPreference = previous.analysis_preference;
  const newPreference = incoming.analysis_preference;
  const preference = oldPreference && (!newPreference || BigInt(oldPreference.version) > BigInt(newPreference.version))
    ? oldPreference
    : newPreference;
  const oldMaintenance = previous.maintenance;
  const newMaintenance = incoming.maintenance;
  const maintenance = oldMaintenance && (!newMaintenance || (oldMaintenance.authority_id === newMaintenance.authority_id && BigInt(oldMaintenance.version) > BigInt(newMaintenance.version)))
    ? oldMaintenance
    : newMaintenance;
  const current = {
    ...(BigInt(previous.version) > BigInt(incoming.version) ? previous : incoming),
    ...(preference ? { analysis_preference: preference } : {}),
    ...(maintenance ? { maintenance } : {}),
  };
  const oldStatus = previous.prefill_status;
  const newStatus = incoming.prefill_status;
  const rank = (state: string) => state === "queued" ? 0 : state === "issued" ? 1 : 2;
  if (previous.version === incoming.version && oldStatus && newStatus && oldStatus.attempt_id === newStatus.attempt_id && rank(oldStatus.state) > rank(newStatus.state)) {
    return { ...current, prefill_status: oldStatus };
  }
  return current;
}

export function mergeKnowledgeObjects(old: KnowledgeObject[], incoming: KnowledgeObject[]): KnowledgeObject[] {
  const byId = new Map(old.map(object => [object.id, object]));
  for (const value of incoming) byId.set(value.id, currentObject(byId.get(value.id), value));
  return [...byId.values()];
}
