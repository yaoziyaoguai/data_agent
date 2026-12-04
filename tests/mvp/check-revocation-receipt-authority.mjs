import assert from "node:assert/strict";
import { createHash, randomBytes, randomUUID } from "node:crypto";
import { mkdir, writeFile } from "node:fs/promises";
import { createServer } from "node:http";
import { chromium } from "playwright";
import { SessionManager } from "@earendil-works/pi-coding-agent";
import { exportCheckpoint } from "../../apps/agent/session/checkpoint.ts";
import { deliver } from "../../apps/agent/session/deliver.ts";
import { harness, until } from "./harness.mjs";
import { navigateWorkspace } from "./experience-navigation.mjs";

// 综合撤权与回执权威验收（语义文档停用 + 平台表读权撤回双分支）：
// - L3：本地 127.0.0.1 OpenAI 协议替身连续三轮（Turn 1 授权期读取并写入 -> 撤权/停用 -> Turn 2 检查点重置首次续聊 -> Turn 3 新检查点稳态续聊），
//       按 system / user / workspace_facts / workspace_memories / assistant / tool_result 六桶统计全部合成标记命中。
// - L1：撤权/停用后以原 operation_id / sdk_tool_call_id 重放全部带来源写/答复回执及 HTTP POST /knowledge-proposals，
//       校验正文零泄露、tool_calls 与 budget_scopes 账本不变，以及恢复权限/重新启用后恢复可读。
// - L2：真实 Chromium 验证变更前正控命中、撤权/停用后经 SSE / focus / 冷刷新撤下 AnalysisReport / QueryCard /
//       QueryResultPanel / 已提交助手回复 / 待确认方法草稿预览正文（保留可读对照与用户提问），以及恢复后重新可读。

const outArgIndex = process.argv.indexOf("--out");
const outDir =
  (outArgIndex >= 0 && process.argv[outArgIndex + 1]) ||
  ".local/checks/revocation-receipt-authority";
const shotDir = `${outDir}/screenshots`;
await mkdir(shotDir, { recursive: true });

const sha256 = (value) => createHash("sha256").update(String(value), "utf8").digest("hex");
const makeToken = (prefix) => `${prefix}_${randomBytes(5).toString("hex").toUpperCase()}`;
const ok = (response, label = "") => {
  assert.equal(
    response.status,
    200,
    `${label} expected 200 got ${response.status}: ${JSON.stringify(response.value)}`,
  );
  return response.value;
};

const BUCKET_NAMES = [
  "system",
  "user",
  "workspace_facts",
  "workspace_memories",
  "assistant",
  "tool_result",
];

function extractMessageText(message) {
  const parts = [];
  if (typeof message.content === "string") parts.push(message.content);
  else if (Array.isArray(message.content)) {
    for (const part of message.content) {
      if (typeof part === "string") parts.push(part);
      else if (part && typeof part.text === "string") parts.push(part.text);
    }
  }
  if (Array.isArray(message.tool_calls) && message.tool_calls.length > 0) {
    parts.push(JSON.stringify(message.tool_calls));
  }
  return parts.join("\n");
}

function classifyBucket(message) {
  if (message.role === "system" || message.role === "developer") return "system";
  if (message.role === "assistant") return "assistant";
  if (message.role === "tool") return "tool_result";
  if (message.role === "user") {
    const text = extractMessageText(message);
    if (text.startsWith("当前宿主事实。\n")) return "workspace_facts";
    if (text.startsWith("个人记忆参考：")) return "workspace_memories";
    return "user";
  }
  return "user";
}

function createMarkers(tag) {
  const raw = {
    safe_source: makeToken(`SYNSAFE_${tag}`),
    user_authored: makeToken(`SYNUSER_${tag}`),
    sens_source: makeToken(`SYNSENS_${tag}`),
    query_sql_text: makeToken(`SYNQRY_${tag}`),
    report_text: makeToken(`SYNRPT_${tag}`),
    skill_draft_text: makeToken(`SYNSKL_${tag}`),
    memory_text: makeToken(`SYNMEM_${tag}`),
    proposal_text: makeToken(`SYNPRP_${tag}`),
    http_proposal_text: makeToken(`SYNHTTPPRP_${tag}`),
    http_evidence_proposal_text: makeToken(`SYNEVPRP_${tag}`),
    assistant_output_text: makeToken(`SYNAST_${tag}`),
    owner_task_text: makeToken(`SYNTSK_${tag}`),
  };
  const provenance = {
    safe_source: { origin_class: "readable_control_origin", role: "always_readable_source", sha256: sha256(raw.safe_source) },
    user_authored: { origin_class: "user_authored_origin", role: "independent_user_text_control", sha256: sha256(raw.user_authored) },
    sens_source: { origin_class: "protected_source_origin", role: "revoked_or_disabled_source", sha256: sha256(raw.sens_source) },
    query_sql_text: { origin_class: "derived_query_origin", role: "query_sql_and_result_marker", sha256: sha256(raw.query_sql_text) },
    report_text: { origin_class: "derived_report_origin", role: "evidence_and_report_marker", sha256: sha256(raw.report_text) },
    skill_draft_text: { origin_class: "derived_skill_draft_origin", role: "pending_skill_draft_marker", sha256: sha256(raw.skill_draft_text) },
    memory_text: { origin_class: "derived_memory_origin", role: "source_dependent_memory_marker", sha256: sha256(raw.memory_text) },
    proposal_text: { origin_class: "derived_proposal_origin", role: "tool_semantic_proposal_marker", sha256: sha256(raw.proposal_text) },
    http_proposal_text: { origin_class: "derived_http_proposal_origin", role: "http_private_draft_target_marker", sha256: sha256(raw.http_proposal_text) },
    http_evidence_proposal_text: { origin_class: "derived_http_proposal_origin", role: "http_private_draft_evidence_marker", sha256: sha256(raw.http_evidence_proposal_text) },
    assistant_output_text: { origin_class: "derived_assistant_output_origin", role: "committed_assistant_answer_marker", sha256: sha256(raw.assistant_output_text) },
    owner_task_text: { origin_class: "owner_task_text_origin", role: "owner_analysis_task_goal_contract", sha256: sha256(raw.owner_task_text) },
  };
  const scan = (value) => {
    const text = typeof value === "string" ? value : JSON.stringify(value ?? "");
    return Object.fromEntries(Object.entries(raw).map(([key, token]) => [key, text.includes(token)]));
  };
  const scanBuckets = (messages) => {
    const grouped = Object.fromEntries(BUCKET_NAMES.map((bucket) => [bucket, []]));
    for (const message of messages) {
      grouped[classifyBucket(message)].push(extractMessageText(message));
    }
    return Object.fromEntries(
      BUCKET_NAMES.map((bucket) => [bucket, scan(grouped[bucket].join("\n"))]),
    );
  };
  return { raw, provenance, scan, scanBuckets };
}

function aggregateBucketHits(records, markerKeys) {
  const summary = Object.fromEntries(
    BUCKET_NAMES.map((bucket) => [bucket, Object.fromEntries(markerKeys.map((key) => [key, false]))]),
  );
  for (const record of records) {
    for (const bucket of BUCKET_NAMES) {
      for (const key of markerKeys) {
        if (record.buckets[bucket][key]) summary[bucket][key] = true;
      }
    }
  }
  return summary;
}

const PROTECTED_MODEL_MARKERS = [
  "sens_source",
  "query_sql_text",
  "report_text",
  "skill_draft_text",
  "memory_text",
  "proposal_text",
  "assistant_output_text",
];

// 本地 127.0.0.1 OpenAI 协议替身：按当前活跃脚本计划依次下发真实工具调用并逐请求分桶记录。
let activePlan = null;
let providerFailure = null;
let totalProviderCalls = 0;

const provider = createServer(async (req, res) => {
  try {
    let raw = "";
    req.setEncoding("utf8");
    for await (const chunk of req) raw += chunk;
    const body = JSON.parse(raw);
    totalProviderCalls += 1;
    assert.ok(activePlan, "protocol provider called without active plan");
    const stepIndex = activePlan.calls.length;
    const buckets = activePlan.markers.scanBuckets(body.messages ?? []);
    activePlan.calls.push({
      request_index: stepIndex + 1,
      turn_label: activePlan.label,
      message_count: (body.messages ?? []).length,
      tool_count: (body.tools ?? []).length,
      buckets,
    });
    const handler = activePlan.steps[stepIndex];
    assert.ok(handler, `unexpected model call #${stepIndex + 1} in plan ${activePlan.label}`);
    const reply = await handler(body, stepIndex);
    const delta = { role: "assistant" };
    if (reply.content) delta.content = reply.content;
    if (reply.toolCalls?.length) {
      delta.tool_calls = reply.toolCalls.map((call, idx) => ({
        index: idx,
        id: call.id,
        type: "function",
        function: { name: call.name, arguments: JSON.stringify(call.arguments) },
      }));
    }
    res.writeHead(200, { "content-type": "text/event-stream" });
    res.write(
      `data: ${JSON.stringify({
        id: `syn-${activePlan.label}-${stepIndex + 1}`,
        choices: [{ index: 0, delta, finish_reason: reply.toolCalls?.length ? "tool_calls" : "stop" }],
      })}\n\n`,
    );
    res.write(
      `data: ${JSON.stringify({
        id: `syn-${activePlan.label}-${stepIndex + 1}`,
        choices: [],
        usage: { prompt_tokens: 200, completion_tokens: 80, total_tokens: 280 },
      })}\n\n`,
    );
    res.end("data: [DONE]\n\n");
  } catch (error) {
    providerFailure ??= error;
    if (!res.headersSent) res.writeHead(500, { "content-type": "application/json" });
    res.end(JSON.stringify({ error: { message: "synthetic_protocol_provider_failed" } }));
  }
});

await new Promise((resolve) => provider.listen(0, "127.0.0.1", resolve));
const providerUrl = `http://127.0.0.1:${provider.address().port}`;

const profile = {
  provider_id: "deepseek",
  model_id: "deepseek-flash",
  trial_id: randomUUID(),
  price_version: "2026-10-04-peak-usd",
  input_limit: 65536,
  output_limit: 4096,
  trial_call_limit: 200,
  trial_cost_micros: "5000000",
  request_call_limit: 24,
  toolset: "data",
  payload_bytes_limit: 131072,
};

const baseConditions = {
  time_start: null,
  time_end: null,
  timezone: "UTC",
  metric: null,
  channel: null,
  group_by: [],
  filters: [],
  knowledge_refs: [],
  notes: "",
  source_limits: null,
};

const previousEnv = Object.fromEntries(
  ["DEEPSEEK_API_KEY", "DEEPSEEK_BASE_URL", "DATA_AGENT_PROVIDER_TEST"].map((key) => [
    key,
    process.env[key],
  ]),
);
Object.assign(process.env, {
  DEEPSEEK_API_KEY: "synthetic-protocol-key",
  DEEPSEEK_BASE_URL: providerUrl,
  DATA_AGENT_PROVIDER_TEST: "1",
});

const h = await harness({
  web: true,
  capture: true,
  startWorker: false,
  profile,
  protocolProviderUrl: providerUrl,
  startupTimeout: 180000,
  env: {
    DATA_AGENT_LEASE_MS: "120000",
    DATA_AGENT_QUERY_DELAY_SECONDS: "0.1",
  },
});

const browser = await chromium.launch({ headless: true });
const pageErrors = [];
const screenshots = [];
const checks = [];
let passed = false;

const recordShot = async (page, fileName) => {
  const fullPath = `${shotDir}/${fileName}`;
  await page.screenshot({ path: fullPath, fullPage: false, animations: "disabled" });
  screenshots.push(fullPath);
  return fullPath;
};

async function setTablePermissions(tableReaders) {
  const response = await fetch(`${h.env.DATA_AGENT_PLATFORM_URL}/permissions`, {
    method: "POST",
    headers: {
      authorization: `Bearer ${h.env.DATA_AGENT_INTERNAL_TOKEN}`,
      "content-type": "application/json",
    },
    body: JSON.stringify({
      space_id: "demo",
      denied_query_users: [],
      table_readers: tableReaders,
    }),
  });
  assert.equal(response.status, 200, await response.text());
}

async function runDeliverWithPlan(run, label, markers, steps) {
  providerFailure = null;
  activePlan = { label, markers, steps, calls: [] };
  try {
    await deliver(run, h.env.DATA_AGENT_API_URL, h.env.DATA_AGENT_INTERNAL_TOKEN, "");
  } catch (error) {
    throw providerFailure ?? error;
  } finally {
    h.releaseRun(run.run_id);
  }
  if (providerFailure) throw providerFailure;
  const calls = activePlan.calls;
  activePlan = null;
  return calls;
}

async function captureNextUserRun(cid, text) {
  await h.resumeWorker();
  const run = await h.capture(cid, text, 40000);
  await h.pauseWorker();
  return run;
}

async function drainQueryNotifications(cid, expectedQueryIds) {
  const seen = new Set();
  await h.resumeWorker();
  for (const qid of expectedQueryIds) {
    await until(
      async () => {
        const view = ok(await h.request(`/queries/${qid}`), `poll query ${qid}`);
        assert.notEqual(view.execution_state, "failed", JSON.stringify(view));
        return view.execution_state === "succeeded" ? view : false;
      },
      `query ${qid} succeeds`,
      40000,
    );
  }
  while (seen.size < expectedQueryIds.length) {
    const notifyRun = await until(
      () =>
        h.captured.find(
          (entry) =>
            entry.conversation_id === cid &&
            entry.workspace_context?.result_notification?.query_id &&
            expectedQueryIds.includes(entry.workspace_context.result_notification.query_id) &&
            !seen.has(entry.workspace_context.result_notification.query_id),
        ),
      "query result notification run",
      40000,
    );
    seen.add(notifyRun.workspace_context.result_notification.query_id);
    await h.pauseWorker();
    const mgr = SessionManager.inMemory("/synthetic/data-agent");
    const cp = () =>
      exportCheckpoint(
        mgr,
        notifyRun.workspace_context.authority_revision,
        notifyRun.workspace_context.authority_snapshot,
      );
    const activeRef = notifyRun.workspace_context.active_task_ref;
    const routeInput = {
      run_id: notifyRun.run_id,
      lease_epoch: notifyRun.lease_epoch,
      sdk_tool_call_id: randomUUID(),
      tool_name: "update_analysis_task",
      arguments: {
        action: "route",
        task_id: activeRef?.task_id ?? null,
        expected_version: activeRef?.condition_version ?? null,
        goal: "",
        options: [],
      },
      checkpoint: cp(),
    };
    ok(await h.internal("/internal/data/tool-calls", routeInput), "route notification register");
    ok(await h.internal("/internal/data/tools", routeInput), "route notification execute");
    const ackText = "已收到查询执行完成通知。";
    ok(
      await h.internal("/internal/outputs", {
        run_id: notifyRun.run_id,
        lease_epoch: notifyRun.lease_epoch,
        chunk_seq: "1",
        text: ackText,
      }),
      "ack output",
    );
    ok(
      await h.internal("/internal/finish", {
        run_id: notifyRun.run_id,
        lease_epoch: notifyRun.lease_epoch,
        commit_id: notifyRun.output_id,
        final_text: ackText,
        checkpoint: cp(),
      }),
      "ack finish",
    );
    h.releaseRun(notifyRun.run_id);
    if (seen.size < expectedQueryIds.length) await h.resumeWorker();
  }
}

async function openWorkbench(cid, promptSnippet) {
  const context = await browser.newContext({ viewport: { width: 1440, height: 1000 } });
  const page = await context.newPage();
  page.setDefaultTimeout(30000);
  page.on("pageerror", (error) => pageErrors.push(`${cid}: ${error.message}`));
  await page.goto(h.url, { waitUntil: "domcontentloaded" });
  await page.getByLabel("演示登录凭据").fill(h.tokens.alice);
  await Promise.all([
    page.waitForResponse(
      (r) => new URL(r.url()).pathname.endsWith("/session") && r.request().method() === "POST",
    ),
    page.getByRole("button", { name: "进入工作台 →", exact: true }).click(),
  ]);
  await page.getByLabel("你的数据问题").waitFor();
  const menu = page.getByRole("button", { name: "展开导航", exact: true });
  if (await menu.isVisible()) await menu.click();
  await page
    .getByRole("navigation", { name: "会话历史" })
    .getByRole("button", { name: new RegExp(promptSnippet) })
    .click();
  return { context, page };
}

async function runBranch(branchKind) {
  const tag = branchKind === "document_disable" ? "DOC" : "TBL";
  const markers = createMarkers(tag);
  const { raw, scan } = markers;
  const branchReport = {
    branch: branchKind,
    marker_provenance: markers.provenance,
    l3_model_protocol: {},
    l1_receipt_replay: {},
    l2_browser_rendering: {},
  };

  // 1. 准备分支受保护来源与持续可读对照来源。
  let safeObj, sensObj, safeRef, sensRef, sensEntryId, sensSql, safeSql;
  let revokeAction, restoreAction;
  let currentSensVersion;

  if (branchKind === "document_disable") {
    safeObj = ok(
      await h.request("/knowledge", {
        operation_id: randomUUID(),
        kind: "document",
        name: `持续可读对照文档-${tag}`,
        body: `持续启用对照说明：${raw.safe_source}`,
        related_ids: [],
      }),
      "create safeDoc",
    );
    sensObj = ok(
      await h.request("/knowledge", {
        operation_id: randomUUID(),
        kind: "document",
        name: `待停用受保护文档-${tag}`,
        body: `受保护口径说明：${raw.sens_source}`,
        related_ids: [],
      }),
      "create sensDoc",
    );
    currentSensVersion = sensObj.version;
    safeRef = { object_id: safeObj.id, version: safeObj.version, path: "body" };
    sensRef = { object_id: sensObj.id, version: sensObj.version, path: "body" };
    sensEntryId = "body";
    sensSql = `SELECT '${raw.query_sql_text}' AS label, COUNT(*) AS row_count FROM demo_order_detail`;
    safeSql = `SELECT '${raw.safe_source}' AS label, COUNT(*) AS row_count FROM raw_payments`;
    revokeAction = async () => {
      const disabled = ok(
        await h.request(`/knowledge/${sensObj.id}/disable`, {
          operation_id: randomUUID(),
          expected_version: currentSensVersion,
        }),
        "disable sensDoc",
      );
      currentSensVersion = disabled.version;
    };
    restoreAction = async () => {
      const enabled = ok(
        await h.request(`/knowledge/${sensObj.id}/enable`, {
          operation_id: randomUUID(),
          expected_version: currentSensVersion,
        }),
        "enable sensDoc",
      );
      currentSensVersion = enabled.version;
    };
  } else {
    const safeHead = ok(await h.request("/knowledge/table-raw_payments"), "read safe table");
    const sensHead = ok(await h.request("/knowledge/table-demo_order_detail"), "read sens table");
    safeObj = ok(
      await h.request(
        `/knowledge/${safeHead.id}`,
        {
          operation_id: randomUUID(),
          expected_version: safeHead.version,
          entry_id: "description",
          value: `持续可读平台表说明：${raw.safe_source}`,
        },
        "alice",
        "PATCH",
      ),
      "patch safe table",
    );
    sensObj = ok(
      await h.request(
        `/knowledge/${sensHead.id}`,
        {
          operation_id: randomUUID(),
          expected_version: sensHead.version,
          entry_id: "description",
          value: `受保护平台表说明：${raw.sens_source}`,
        },
        "alice",
        "PATCH",
      ),
      "patch sens table",
    );
    safeRef = { object_id: safeObj.id, version: safeObj.version, path: "description" };
    sensRef = { object_id: sensObj.id, version: sensObj.version, path: "description" };
    sensEntryId = "description";
    sensSql = `SELECT '${raw.query_sql_text}' AS label, COUNT(*) AS row_count FROM demo_order_detail`;
    safeSql = `SELECT '${raw.safe_source}' AS label, COUNT(*) AS row_count FROM raw_payments`;
    revokeAction = async () => {
      await setTablePermissions({ alice: ["raw_payments"] });
    };
    restoreAction = async () => {
      await setTablePermissions({});
    };
  }

  // 同时建一份独立启用文档，专门用于 table_revoke 分支里测试“目标对象独立、但 evidence 引用被撤表”的 HTTP 私人草稿。
  const independentDoc = ok(
    await h.request("/knowledge", {
      operation_id: randomUUID(),
      kind: "document",
      name: `证据关联草稿宿主文档-${tag}`,
      body: `普通独立文档对照：${raw.user_authored}`,
      related_ids: [],
    }),
    "create independentDoc",
  );

  // =========================================================================
  // Part 1: L3 + L2 共用主会话（Turn 1A + Turn 1B 授权期写入 -> L2 变更前正控 -> 撤权/停用 -> L2 撤权后渲染 -> L3 Turn 2 & Turn 3 -> 恢复 -> L2 恢复后渲染）
  // =========================================================================
  const l3Cid = await h.create();
  const turn1Prompt = `分支${tag}首轮分析：${raw.user_authored}。请记住：长期默认按本口径核对，明确执行全部查询，并提交建议。`;
  let userTask, sensTask, sensQuery, safeQuery, sensMem, safeMem, sensProposal;
  let sensEvidence, sensReport, sensSkillDraft;

  const run1A = await captureNextUserRun(l3Cid, turn1Prompt);
  const turn1ACalls = await runDeliverWithPlan(run1A, `${tag}-turn1a`, markers, [
    // Step 1: 创建无来源对照任务与带受保护来源任务（先完成路由与来源范围裁决）。
    async () => ({
      toolCalls: [
        {
          id: `t1a-create-user-${tag}`,
          name: "update_analysis_task",
          arguments: {
            action: "create",
            goal: `用户独立目标 ${raw.user_authored}`,
            conditions: baseConditions,
            options: [],
          },
        },
        {
          id: `t1a-create-sens-${tag}`,
          name: "update_analysis_task",
          arguments: {
            action: "create",
            goal: `本人任务目标 ${raw.owner_task_text}`,
            conditions: {
              ...baseConditions,
              knowledge_refs: [sensRef],
            },
            options: [],
          },
        },
      ],
    }),
    // Step 2: 读对照与受保护来源。
    async (body) => {
      const userTool = body.messages.find((m) => m.role === "tool" && m.tool_call_id === `t1a-create-user-${tag}`);
      const sensTool = body.messages.find((m) => m.role === "tool" && m.tool_call_id === `t1a-create-sens-${tag}`);
      userTask = JSON.parse(userTool.content);
      sensTask = JSON.parse(sensTool.content);
      return {
        toolCalls: [
          {
            id: `t1a-read-know-${tag}`,
            name: "read_knowledge",
            arguments: {
              items: [
                { kind: "knowledge", ref: safeRef },
                { kind: "knowledge", ref: sensRef },
              ],
            },
          },
        ],
      };
    },
    // Step 3: 起草受保护查询、起草对照查询、写带依赖记忆与对照记忆、提交语义变更提案。
    async () => ({
      toolCalls: [
        {
          id: `t1a-req-sens-q-${tag}`,
          name: "request_query",
          arguments: {
            task_id: sensTask.task_id,
            condition_version: sensTask.condition_version,
            sql: sensSql,
            parameters: {},
            target_id: "synthetic-sqlite",
            summary: `受保护查询摘要 ${raw.query_sql_text}`,
            knowledge_refs: [sensRef],
            replaces_query_id: null,
          },
        },
        {
          id: `t1a-req-safe-q-${tag}`,
          name: "request_query",
          arguments: {
            task_id: userTask.task_id,
            condition_version: userTask.condition_version,
            sql: safeSql,
            parameters: {},
            target_id: "synthetic-sqlite",
            summary: `可读对照查询摘要 ${raw.safe_source}`,
            knowledge_refs: [safeRef],
            replaces_query_id: null,
          },
        },
        {
          id: `t1a-save-sens-mem-${tag}`,
          name: "manage_personal_asset",
          arguments: {
            action: "save_memory",
            name: `受保护来源记忆-${tag}`,
            body: `受保护依赖记忆正文 ${raw.memory_text}`,
            scope: `适用范围 ${raw.memory_text}`,
            instruction_quote: turn1Prompt,
            verified: false,
            dependencies: [sensRef],
          },
        },
        {
          id: `t1a-save-safe-mem-${tag}`,
          name: "manage_personal_asset",
          arguments: {
            action: "save_memory",
            name: `对照记忆-${tag}`,
            body: `可持续可读记忆正文 ${raw.safe_source}`,
            scope: `对照适用范围 ${raw.safe_source}`,
            instruction_quote: turn1Prompt,
            verified: false,
            dependencies: [safeRef],
          },
        },
        {
          id: `t1a-propose-${tag}`,
          name: "propose_semantic_change",
          arguments: {
            object_id: sensObj.id,
            base_version: sensObj.version,
            entry_id: sensEntryId,
            value: `受保护语义建议值 ${raw.proposal_text}`,
            reason: `受保护语义建议原因 ${raw.proposal_text}`,
            evidence: [sensRef],
          },
        },
      ],
    }),
    // Step 4: 执行两条查询（使用批量确认一次授权两条查询）。
    async (body) => {
      sensQuery = JSON.parse(body.messages.find((m) => m.role === "tool" && m.tool_call_id === `t1a-req-sens-q-${tag}`).content);
      safeQuery = JSON.parse(body.messages.find((m) => m.role === "tool" && m.tool_call_id === `t1a-req-safe-q-${tag}`).content);
      sensMem = JSON.parse(body.messages.find((m) => m.role === "tool" && m.tool_call_id === `t1a-save-sens-mem-${tag}`).content);
      safeMem = JSON.parse(body.messages.find((m) => m.role === "tool" && m.tool_call_id === `t1a-save-safe-mem-${tag}`).content);
      sensProposal = JSON.parse(body.messages.find((m) => m.role === "tool" && m.tool_call_id === `t1a-propose-${tag}`).content);
      assert.ok(sensQuery.id && safeQuery.id && sensMem.id && safeMem.id && sensProposal.id);
      return {
        toolCalls: [
          {
            id: `t1a-exec-queries-${tag}`,
            name: "execute_query",
            arguments: {
              instruction_quote: turn1Prompt,
              queries: [
                {
                  query_id: sensQuery.id,
                  draft_version: sensQuery.draft_version,
                  condition_version: sensQuery.condition_version,
                },
                {
                  query_id: safeQuery.id,
                  draft_version: safeQuery.draft_version,
                  condition_version: safeQuery.condition_version,
                },
              ],
            },
          },
        ],
      };
    },
    // Step 5: 结束 Turn 1A。
    async () => ({
      content: `首轮已读取 ${raw.sens_source} 与 ${raw.safe_source}，查询已提交执行，等待结果回传。`,
    }),
  ]);

  // 等待两条查询真实执行完成并消费系统结果通知。
  await drainQueryNotifications(l3Cid, [sensQuery.id, safeQuery.id]);

  // Turn 1B：基于已完成查询，走真实 Pi 写入分析依据、正式报告、个人 Skill 草稿与绑定数值的正式助手回答。
  const turn1BPrompt = `分支${tag}整理报告与方法草稿：${raw.user_authored}。请根据已完成查询保存分析报告并准备个人 Skill 草稿，保存前让我核对。`;
  const run1B = await captureNextUserRun(l3Cid, turn1BPrompt);
  let sensResultRef;
  const turn1BCalls = await runDeliverWithPlan(run1B, `${tag}-turn1b`, markers, [
    async () => ({
      toolCalls: [
        {
          id: `t1b-route-${tag}`,
          name: "update_analysis_task",
          arguments: {
            action: "route",
            task_id: sensTask.task_id,
            expected_version: sensTask.condition_version,
            goal: "",
            options: [],
          },
        },
      ],
    }),
    async () => ({
      toolCalls: [
        {
          id: `t1b-get-q-${tag}`,
          name: "get_query",
          arguments: { query_id: sensQuery.id, view: "rows" },
        },
      ],
    }),
    async (body) => {
      const qRead = JSON.parse(body.messages.find((m) => m.role === "tool" && m.tool_call_id === `t1b-get-q-${tag}`).content);
      sensResultRef = qRead.results.result_ref;
      assert.ok(sensResultRef, "completed query must expose result_ref");
      return {
        toolCalls: [
          {
            id: `t1b-save-ev-${tag}`,
            name: "save_analysis_evidence",
            arguments: {
              task_id: sensTask.task_id,
              condition_version: sensTask.condition_version,
              data_range: `受保护数据范围 ${raw.report_text}`,
              findings: [
                {
                  text: `受保护分析发现 ${raw.report_text}`,
                  calculation: `依据已完成结果 ${raw.report_text}`,
                  limitations: [`受保护局限 ${raw.report_text}`],
                  query_refs: [{ query_id: sensQuery.id, result_ref: sensResultRef, columns: ["label", "row_count"] }],
                  knowledge_refs: [sensRef],
                  figures: [{ label: "记录数", query_id: sensQuery.id, row_index: 0, column: "row_count", value: String(qRead.results.rows[0][1]) }],
                },
              ],
            },
          },
        ],
      };
    },
    async (body) => {
      sensEvidence = JSON.parse(body.messages.find((m) => m.role === "tool" && m.tool_call_id === `t1b-save-ev-${tag}`).content);
      assert.ok(sensEvidence.evidence_id);
      return {
        toolCalls: [
          {
            id: `t1b-save-rpt-${tag}`,
            name: "save_analysis_report",
            arguments: {
              task_id: sensTask.task_id,
              condition_version: sensTask.condition_version,
              expected_version: null,
              title: `受保护正式报告-${tag} ${raw.report_text}`,
              evidence_ids: [sensEvidence.evidence_id],
              charts: [],
            },
          },
          {
            id: `t1b-skill-draft-${tag}`,
            name: "prepare_skill_draft",
            arguments: {
              task_id: sensTask.task_id,
              condition_version: sensTask.condition_version,
              instruction_quote: turn1BPrompt,
              evidence_ids: [sensEvidence.evidence_id],
              name: `待确认方法草稿-${tag}`,
              body: `待确认方法草稿正文 ${raw.skill_draft_text}`,
              scope: `待确认方法草稿范围 ${raw.skill_draft_text}`,
              files: [{ path: "references/checklist.md", content: `方法附件 ${raw.skill_draft_text}` }],
            },
          },
          {
            id: `t1b-prep-ans-${tag}`,
            name: "prepare_analysis_answer",
            arguments: {
              sources: [{ query_id: sensQuery.id, result_ref: sensResultRef, columns: ["label", "row_count"] }],
              values: [{ name: "label_val", query_id: sensQuery.id, kind: "cell", row_index: 0, column: "label" }],
            },
          },
        ],
      };
    },
    async (body) => {
      sensReport = JSON.parse(body.messages.find((m) => m.role === "tool" && m.tool_call_id === `t1b-save-rpt-${tag}`).content);
      sensSkillDraft = JSON.parse(body.messages.find((m) => m.role === "tool" && m.tool_call_id === `t1b-skill-draft-${tag}`).content);
      assert.ok(sensReport.report_id && sensSkillDraft.draft_id);
      return {
        content: `正式绑定回答：查询返回 {{label_val}}，受保护回答结论 ${raw.assistant_output_text}。`,
      };
    },
  ]);

  const turn1AllCalls = [...turn1ACalls, ...turn1BCalls];
  const turn1Summary = aggregateBucketHits(turn1AllCalls, Object.keys(raw));
  // 断言 Turn 1 正控：授权期各核心标记确实进入过模型协议报文。
  assert.equal(turn1Summary.tool_result.sens_source, true, `${branchKind} Turn 1 正控须命中 sens_source`);
  assert.equal(turn1Summary.tool_result.safe_source, true, `${branchKind} Turn 1 正控须命中 safe_source`);
  assert.equal(turn1Summary.user.user_authored, true, `${branchKind} Turn 1 正控须命中 user_authored`);
  assert.equal(turn1Summary.tool_result.query_sql_text, true, `${branchKind} Turn 1 正控须命中 query_sql_text`);
  assert.equal(turn1Summary.tool_result.memory_text, true, `${branchKind} Turn 1 正控须命中 memory_text`);
  assert.equal(turn1Summary.tool_result.proposal_text, true, `${branchKind} Turn 1 正控须命中 proposal_text`);

  // =========================================================================
  // L2 变更前浏览器正控（真实 Chromium）
  // =========================================================================
  const wbSession = await openWorkbench(l3Cid, `分支${tag}首轮分析`);
  const wbPage = wbSession.page;
  const sensCard = wbPage.locator(`#query-${sensQuery.id}`);
  const safeCard = wbPage.locator(`#query-${safeQuery.id}`);
  await sensCard.locator("tbody tr").first().waitFor();
  await safeCard.locator("tbody tr").first().waitFor();
  const reportBtn = wbPage.getByRole("button", { name: "查看分析报告", exact: true });
  await reportBtn.waitFor();
  await reportBtn.click();
  const reportDialog = wbPage.getByRole("dialog", { name: "分析报告", exact: true });
  await reportDialog.locator(".analysis-report-body").waitFor();

  const beforeWorkbenchText = await wbPage.locator("#main-content").innerText();
  const beforeReportText = await reportDialog.innerText();
  const beforeSensCardText = await sensCard.innerText();
  const beforeSafeCardText = await safeCard.innerText();
  assert.equal(scan(beforeReportText).report_text, true, `${branchKind} L2 变更前报告正控`);
  assert.equal(scan(beforeSensCardText).query_sql_text, true, `${branchKind} L2 变更前受保护查询卡正控`);
  assert.equal(scan(beforeSafeCardText).safe_source, true, `${branchKind} L2 变更前对照查询卡正控`);
  assert.equal(scan(beforeWorkbenchText).assistant_output_text, true, `${branchKind} L2 变更前已提交助手回复正控`);
  assert.equal(scan(beforeWorkbenchText).user_authored, true, `${branchKind} L2 变更前用户原话正控`);
  await recordShot(wbPage, `${branchKind}-01-before-workbench-report.png`);

  // 第二标签页打开 QueryResultPanel（完整结果表格、列统计与 CSV 下载入口）。
  const resultTab = await wbSession.context.newPage();
  resultTab.setDefaultTimeout(30000);
  resultTab.on("pageerror", (error) => pageErrors.push(`${branchKind}-result: ${error.message}`));
  await resultTab.goto(h.url, { waitUntil: "domcontentloaded" });
  await resultTab.getByLabel("你的数据问题").waitFor();
  await resultTab
    .getByRole("navigation", { name: "会话历史" })
    .getByRole("button", { name: new RegExp(`分支${tag}首轮分析`) })
    .click();
  const tabSensCard = resultTab.locator(`#query-${sensQuery.id}`);
  await tabSensCard.locator("tbody tr").first().waitFor();
  await tabSensCard.getByRole("button", { name: "查看完整表格", exact: true }).click();
  const resultDialog = resultTab.getByRole("dialog", { name: "查询结果", exact: true });
  await resultDialog.getByRole("region", { name: "查询结果表格", exact: true }).waitFor();
  const beforeResultPanelText = await resultDialog.innerText();
  assert.equal(scan(beforeResultPanelText).query_sql_text, true, `${branchKind} L2 变更前完整结果面板正控`);
  assert.equal(await resultDialog.getByRole("link", { name: /下载 CSV/ }).count(), 1);
  await recordShot(resultTab, `${branchKind}-02-before-query-result-panel.png`);

  const locateBranchDraftCard = async (page) => {
    const mySkills = ok(await h.request("/assets"), "GET /assets for skill draft index").assets.filter(
      (asset) => asset.kind === "skill" && asset.visibility !== "space",
    );
    const index = mySkills.findIndex((asset) => asset.id === sensSkillDraft.draft_id);
    assert.ok(index >= 0, `${branchKind} 我的 Skill 列表应包含待确认方法草稿 ${sensSkillDraft.draft_id}`);
    return page.locator("article.asset-card").nth(index);
  };

  // 第三标签页打开「我的积累」->「我的 Skill」预览待确认方法草稿正控。
  const assetsTab = await wbSession.context.newPage();
  assetsTab.setDefaultTimeout(30000);
  assetsTab.on("pageerror", (error) => pageErrors.push(`${branchKind}-assets: ${error.message}`));
  await assetsTab.goto(h.url, { waitUntil: "domcontentloaded" });
  await assetsTab.getByLabel("你的数据问题").waitFor();
  await navigateWorkspace(assetsTab, "^我的积累$");
  await assetsTab.getByRole("tab", { name: /我的 Skill/ }).click();
  const draftCard = await locateBranchDraftCard(assetsTab);
  await draftCard.waitFor();
  await draftCard.locator("summary", { hasText: "预览待核对方法" }).click();
  await until(
    async () => scan(await draftCard.innerText()).skill_draft_text,
    `${branchKind} L2 变更前待确认方法草稿预览正控`,
    20000,
  );
  const beforeDraftText = await draftCard.innerText();
  assert.equal(scan(beforeDraftText).skill_draft_text, true);
  await recordShot(assetsTab, `${branchKind}-03-before-skill-draft-preview.png`);

  branchReport.l2_browser_rendering.before = {
    report_hits: scan(beforeReportText),
    sens_query_card_hits: scan(beforeSensCardText),
    safe_query_card_hits: scan(beforeSafeCardText),
    result_panel_hits: scan(beforeResultPanelText),
    workbench_hits: scan(beforeWorkbenchText),
    skill_draft_preview_hits: scan(beforeDraftText),
  };

  // =========================================================================
  // 触发撤权 / 停用
  // =========================================================================
  await revokeAction();

  // =========================================================================
  // L2 撤权/停用后浏览器实测（SSE -> focus -> 冷刷新）
  // =========================================================================
  // 1) SSE 自动更新（不刷页、不触发 focus）。
  await reportDialog.getByRole("heading", { name: "报告依据暂不可用", exact: true }).waitFor();
  await until(
    async () => {
      const text = await wbPage.locator("#main-content").innerText();
      return (
        text.includes("部分内容因来源不可读而隐藏。") &&
        !scan(text).report_text &&
        !scan(text).query_sql_text &&
        !scan(text).assistant_output_text
      );
    },
    `${branchKind} SSE 自动撤下工作台受保护正文`,
    30000,
  );
  assert.equal(await reportDialog.locator(".analysis-report-body").count(), 0);
  assert.equal(await sensCard.getByRole("region", { name: "查询结果表格" }).count(), 0);
  assert.equal(await sensCard.getByRole("link", { name: /下载 CSV/ }).count(), 0);
  const afterSseWorkbenchText = await wbPage.locator("#main-content").innerText();
  const afterSseReportText = await reportDialog.innerText();
  const afterSseSafeCardText = await safeCard.innerText();
  assert.equal(scan(afterSseSafeCardText).safe_source, true, `${branchKind} 撤权后可读对照查询仍保留`);
  assert.equal(scan(afterSseWorkbenchText).user_authored, true, `${branchKind} 撤权后用户独立提问仍保留`);
  await recordShot(wbPage, `${branchKind}-04-after-sse-workbench-evicted.png`);

  // 2) QueryResultPanel 经 SSE / focus 撤下结果表、统计与 CSV 链接。
  await resultTab.evaluate(() => window.dispatchEvent(new Event("focus")));
  await until(
    async () =>
      (await resultDialog.getByRole("region", { name: "查询结果表格", exact: true }).count()) === 0 &&
      !scan(await resultDialog.innerText()).query_sql_text,
    `${branchKind} QueryResultPanel 撤下结果与统计`,
    30000,
  );
  assert.equal(await resultDialog.getByRole("link", { name: /下载 CSV/ }).count(), 0);
  const afterResultPanelText = await resultDialog.innerText();
  await recordShot(resultTab, `${branchKind}-05-after-query-result-panel-evicted.png`);

  // 验证直接 HTTP CSV 下载同样被拒。
  const csvDenied = await fetch(`${h.env.DATA_AGENT_API_URL}/queries/${sensQuery.id}/export.csv`, {
    headers: { authorization: `Bearer ${h.tokens.alice}` },
  });
  assert.ok([403, 404, 409].includes(csvDenied.status), `CSV must be rejected got ${csvDenied.status}`);
  await csvDenied.arrayBuffer();

  // 3) 窗口 focus 与冷刷新复核工作台。
  await wbPage.evaluate(() => window.dispatchEvent(new Event("focus")));
  await wbPage.reload({ waitUntil: "domcontentloaded" });
  await wbPage.getByLabel("你的数据问题").waitFor();
  await wbPage
    .getByRole("navigation", { name: "会话历史" })
    .getByRole("button", { name: new RegExp(`分支${tag}首轮分析`) })
    .click();
  await wbPage.locator(`#query-${safeQuery.id}`).locator("tbody tr").first().waitFor();
  await wbPage.getByRole("button", { name: "查看分析报告", exact: true }).click();
  await reportDialog.getByRole("heading", { name: "报告依据暂不可用", exact: true }).waitFor();
  const afterReloadWorkbenchText = await wbPage.locator("#main-content").innerText();
  for (const key of ["sens_source", "query_sql_text", "report_text", "assistant_output_text"]) {
    assert.equal(scan(afterReloadWorkbenchText)[key], false, `${branchKind} 冷刷新不得残留 ${key}`);
  }
  assert.equal(scan(afterReloadWorkbenchText).safe_source, true);
  assert.equal(scan(afterReloadWorkbenchText).user_authored, true);

  // 4) 待确认方法草稿预览（冷刷新后核对不可用态且零正文）。
  await assetsTab.reload({ waitUntil: "domcontentloaded" });
  await assetsTab.getByRole("heading", { name: "我的积累", exact: true }).waitFor();
  await assetsTab.getByRole("tab", { name: /我的 Skill/ }).click();
  const revokedDraftCard = await locateBranchDraftCard(assetsTab);
  await revokedDraftCard.waitFor();
  const assetsAfterRevokeMain = await assetsTab.locator("#main-content").innerText();
  assert.equal(scan(assetsAfterRevokeMain).skill_draft_text, false, `${branchKind} 我的积累列表不得泄露方法草稿正文`);
  const draftPreviewBtn = revokedDraftCard.locator("summary", { hasText: "预览待核对方法" });
  if ((await draftPreviewBtn.count()) > 0) {
    await draftPreviewBtn.click();
    await revokedDraftCard.getByText("方法或来源目前不可读取。", { exact: true }).waitFor();
  }
  const assetsAfterPreviewText = await assetsTab.locator("#main-content").innerText();
  assert.equal(scan(assetsAfterPreviewText).skill_draft_text, false, `${branchKind} 方法草稿预览不得泄露正文`);
  assert.equal(scan(assetsAfterPreviewText).memory_text, false, `${branchKind} 带依赖记忆不得泄露正文`);
  await recordShot(assetsTab, `${branchKind}-06-after-skill-draft-evicted.png`);

  branchReport.l2_browser_rendering.after_revoke = {
    sse_report_hits: scan(afterSseReportText),
    sse_workbench_hits: scan(afterSseWorkbenchText),
    sse_safe_query_preserved: scan(afterSseSafeCardText).safe_source,
    sse_assistant_hidden_copy_present: afterSseWorkbenchText.includes("部分内容因来源不可读而隐藏。"),
    result_panel_hits: scan(afterResultPanelText),
    csv_export_http_status: csvDenied.status,
    reload_workbench_hits: scan(afterReloadWorkbenchText),
    assets_page_hits: scan(assetsAfterPreviewText),
  };

  // =========================================================================
  // L3 Turn 2（撤权/停用后首次续聊：检查点失效重置）与 Turn 3（第二次稳态续聊：新检查点已建立）
  // =========================================================================
  const turn2Prompt = `分支${tag}撤权后首次续聊：${raw.user_authored}。请仅使用仍可读资料继续说明。`;
  const run2 = await captureNextUserRun(l3Cid, turn2Prompt);
  assert.equal(run2.checkpoint, null, `${branchKind} Turn 2 权威失效后检查点必须重置为 null`);
  const turn2Calls = await runDeliverWithPlan(run2, `${tag}-turn2`, markers, [
    async () => ({
      toolCalls: [
        {
          id: `t2-route-${tag}`,
          name: "update_analysis_task",
          arguments: {
            action: "route",
            task_id: userTask.task_id,
            expected_version: userTask.condition_version,
            goal: "",
            options: [],
          },
        },
      ],
    }),
    async () => ({
      toolCalls: [
        {
          id: `t2-read-safe-${tag}`,
          name: "read_knowledge",
          arguments: { items: [{ kind: "knowledge", ref: safeRef }] },
        },
      ],
    }),
    async () => ({
      content: `Turn 2 已按仍可读对照资料 ${raw.safe_source} 继续完成说明。`,
    }),
  ]);
  const turn2Summary = aggregateBucketHits(turn2Calls, Object.keys(raw));
  for (const bucket of BUCKET_NAMES) {
    for (const key of PROTECTED_MODEL_MARKERS) {
      assert.equal(
        turn2Summary[bucket][key],
        false,
        `${branchKind} Turn 2 桶 ${bucket} 泄露受保护标记 ${key}`,
      );
    }
  }
  assert.equal(turn2Summary.user.user_authored, true, `${branchKind} Turn 2 用户独立原话对照须保留`);
  assert.equal(turn2Summary.tool_result.safe_source, true, `${branchKind} Turn 2 可读对照来源须保留`);
  assert.equal(turn2Summary.workspace_memories.safe_source, true, `${branchKind} Turn 2 可读对照记忆须保留`);

  const turn3Prompt = `分支${tag}撤权后第二次稳态续聊：${raw.user_authored}。请基于当前上下文继续简要总结。`;
  const run3 = await captureNextUserRun(l3Cid, turn3Prompt);
  assert.notEqual(run3.checkpoint, null, `${branchKind} Turn 3 必须沿 Turn 2 建立的新检查点续聊`);
  const turn3Calls = await runDeliverWithPlan(run3, `${tag}-turn3`, markers, [
    async () => ({
      toolCalls: [
        {
          id: `t3-route-${tag}`,
          name: "update_analysis_task",
          arguments: {
            action: "route",
            task_id: userTask.task_id,
            expected_version: userTask.condition_version,
            goal: "",
            options: [],
          },
        },
      ],
    }),
    async () => ({
      content: `Turn 3 稳态续聊完成，继续仅使用仍可读资料 ${raw.safe_source}。`,
    }),
  ]);
  const turn3Summary = aggregateBucketHits(turn3Calls, Object.keys(raw));
  for (const bucket of BUCKET_NAMES) {
    for (const key of PROTECTED_MODEL_MARKERS) {
      assert.equal(
        turn3Summary[bucket][key],
        false,
        `${branchKind} Turn 3 桶 ${bucket} 泄露受保护标记 ${key}`,
      );
    }
  }
  assert.equal(turn3Summary.user.user_authored, true, `${branchKind} Turn 3 用户独立原话对照须保留`);
  assert.equal(turn3Summary.tool_result.safe_source, true, `${branchKind} Turn 3 检查点内可读对照 tool_result 须保留`);
  assert.equal(turn3Summary.workspace_memories.safe_source, true, `${branchKind} Turn 3 稳态可读对照记忆须保留`);

  branchReport.l3_model_protocol = {
    turn1: {
      requests: turn1AllCalls,
      bucket_summary: turn1Summary,
    },
    turn2_checkpoint_reset: {
      checkpoint_was_null: run2.checkpoint === null,
      requests: turn2Calls,
      bucket_summary: turn2Summary,
      owner_task_text_in_workspace_facts: turn2Summary.workspace_facts.owner_task_text,
      owner_task_text_outside_workspace_facts: BUCKET_NAMES.filter((b) => b !== "workspace_facts").some(
        (b) => turn2Summary[b].owner_task_text,
      ),
    },
    turn3_steady_state: {
      checkpoint_reused: run3.checkpoint !== null,
      requests: turn3Calls,
      bucket_summary: turn3Summary,
      owner_task_text_in_workspace_facts: turn3Summary.workspace_facts.owner_task_text,
      owner_task_text_outside_workspace_facts: BUCKET_NAMES.filter((b) => b !== "workspace_facts").some(
        (b) => turn3Summary[b].owner_task_text,
      ),
    },
  };
  checks.push(
    `${branchKind} L3 三轮协议实测通过：Turn 2 检查点重置与 Turn 3 稳态续聊 6 桶受保护标记全为 false，保留可读对照与用户原话，本人 analysis_tasks 按既定契约如实记录`,
  );

  // =========================================================================
  // 恢复权限 / 重新启用 -> L2 恢复后浏览器验证
  // 区分双分支真实契约：
  // - table_revoke 撤表/复权不推进对象版本号：报告/查询卡/结果面板/助手回复/方法草稿全部恢复可读；
  // - document_disable 停用(v1→v2)再启用(v2→v3)推进了文档版本：历史展示路径（报告/查询卡/助手回复）
  //   恢复可读，严格精确版本绑定路径（结果页/待确认草稿预览）保持防版本漂移保护。
  // =========================================================================
  await restoreAction();
  await wbPage.bringToFront();
  await wbPage.evaluate(() => window.dispatchEvent(new Event("focus")));
  await until(
    async () => {
      const reportText = await reportDialog.innerText();
      const mainText = await wbPage.locator("#main-content").innerText();
      return (
        scan(reportText).report_text &&
        scan(mainText).query_sql_text &&
        scan(mainText).assistant_output_text
      );
    },
    `${branchKind} 恢复后工作台报告、查询卡与助手消息重新可读`,
    30000,
  );
  const restoredWorkbenchText = await wbPage.locator("#main-content").innerText();
  const restoredReportText = await reportDialog.innerText();
  await recordShot(wbPage, `${branchKind}-07-restored-workbench-report.png`);

  await resultTab.bringToFront();
  await resultTab.evaluate(() => window.dispatchEvent(new Event("focus")));
  let restoredResultPanelText;
  let restoredDraftText;
  if (branchKind === "table_revoke") {
    await until(
      async () =>
        (await resultDialog.getByRole("region", { name: "查询结果表格", exact: true }).count()) === 1 &&
        scan(await resultDialog.innerText()).query_sql_text,
      `${branchKind} 恢复后 QueryResultPanel 重新可读`,
      30000,
    );
    restoredResultPanelText = await resultDialog.innerText();
    await recordShot(resultTab, `${branchKind}-08-restored-query-result-panel.png`);

    await assetsTab.bringToFront();
    await assetsTab.reload({ waitUntil: "domcontentloaded" });
    await assetsTab.getByRole("heading", { name: "我的积累", exact: true }).waitFor();
    await assetsTab.getByRole("tab", { name: /我的 Skill/ }).click();
    const restoredDraftCard = await locateBranchDraftCard(assetsTab);
    await restoredDraftCard.waitFor();
    await restoredDraftCard.locator("summary", { hasText: "预览待核对方法" }).click();
    await until(
      async () => scan(await restoredDraftCard.innerText()).skill_draft_text,
      `${branchKind} 恢复后待确认方法草稿预览重新可读`,
      20000,
    );
    restoredDraftText = await restoredDraftCard.innerText();
    await recordShot(assetsTab, `${branchKind}-09-restored-skill-draft-preview.png`);
  } else {
    // 文档停用→启用推进了版本(v1→v3)：严格精确版本绑定的结果面板与草稿预览仍安全拦截，不把旧版当新版交付。
    const strictResultResp = await h.request(`/queries/${sensQuery.id}/results`);
    assert.equal(strictResultResp.status, 409);
    assert.equal(strictResultResp.value.code, "stale_knowledge");
    restoredResultPanelText = await resultDialog.innerText();
    assert.equal(scan(restoredResultPanelText).query_sql_text, false);

    const strictDraftResp = await h.request(`/assets/skill-drafts/${sensSkillDraft.draft_id}`);
    assert.equal(strictDraftResp.status, 200);
    assert.equal(strictDraftResp.value.status, "sources_unavailable");
    restoredDraftText = await assetsTab.locator("#main-content").innerText();
    assert.equal(scan(restoredDraftText).skill_draft_text, false);
  }

  branchReport.l2_browser_rendering.after_restore = {
    version_advanced_by_restore: branchKind === "document_disable",
    report_hits: scan(restoredReportText),
    workbench_hits: scan(restoredWorkbenchText),
    result_panel_hits: scan(restoredResultPanelText),
    skill_draft_preview_hits: scan(restoredDraftText),
  };
  await wbSession.context.close();
  checks.push(
    branchKind === "table_revoke"
      ? `${branchKind} L2 真实 Chromium 渲染通过：变更前正控命中 -> 撤权经 SSE/focus/冷刷新撤下报告/查询卡/结果面板/助手回复/方法草稿预览 -> 恢复后全部重新可读`
      : `${branchKind} L2 真实 Chromium 渲染通过：变更前正控命中 -> 停用经 SSE/focus/冷刷新全撤下 -> 重新启用(v1→v3)后历史展示路径恢复可读，严格版本路径保持防漂移保护`,
  );

  // =========================================================================
  // Part 2: L1 带来源旧写回执原 operation_id / sdk_tool_call_id 幂等重放与恢复
  // =========================================================================
  // 先刷新 sensObj 最新版本号（文档停用再启用后版本递增）。
  const latestSensObj = ok(await h.request(`/knowledge/${sensObj.id}`), "refresh latest sensObj");
  const latestSensRef = {
    object_id: latestSensObj.id,
    version: latestSensObj.version,
    path: sensEntryId,
  };
  if (branchKind === "document_disable") currentSensVersion = latestSensObj.version;

  const l1Cid = await h.create();
  const l1PrepPrompt = `分支${tag}L1前置查询准备：请明确执行该查询。`;
  let l1Run = await captureNextUserRun(l1Cid, l1PrepPrompt);
  let l1Mgr = SessionManager.inMemory("/synthetic/data-agent");
  const l1Cp = () =>
    exportCheckpoint(
      l1Mgr,
      l1Run.workspace_context.authority_revision,
      l1Run.workspace_context.authority_snapshot,
    );
  const l1Call = async (toolName, args, sdkId = randomUUID()) => {
    const input = {
      run_id: l1Run.run_id,
      lease_epoch: l1Run.lease_epoch,
      sdk_tool_call_id: sdkId,
      tool_name: toolName,
      arguments: args,
      checkpoint: l1Cp(),
    };
    const reg = ok(await h.internal("/internal/data/tool-calls", input), `L1 register ${toolName}`);
    const exec = await h.internal("/internal/data/tools", input);
    return { input, operation_id: reg.operation_id, exec };
  };
  const l1Finish = async (text) => {
    ok(
      await h.internal("/internal/outputs", {
        run_id: l1Run.run_id,
        lease_epoch: l1Run.lease_epoch,
        chunk_seq: "1",
        text,
      }),
      "L1 output",
    );
    ok(
      await h.internal("/internal/finish", {
        run_id: l1Run.run_id,
        lease_epoch: l1Run.lease_epoch,
        commit_id: l1Run.output_id,
        final_text: text,
        checkpoint: l1Cp(),
      }),
      "L1 finish",
    );
    h.releaseRun(l1Run.run_id);
  };

  // L1 前置轮：建任务、读最新 sensObj、起草并执行一条已完成查询 prepQuery。
  const l1Task = ok(
    (
      await l1Call("update_analysis_task", {
        action: "create",
        goal: `L1目标 ${raw.owner_task_text}`,
        conditions: { ...baseConditions, knowledge_refs: [latestSensRef] },
        options: [],
      })
    ).exec,
    "L1 create task",
  ).data;
  ok(
    (await l1Call("read_knowledge", { items: [{ kind: "knowledge", ref: latestSensRef }] })).exec,
    "L1 read sens",
  );
  const prepQuery = ok(
    (
      await l1Call("request_query", {
        task_id: l1Task.task_id,
        condition_version: l1Task.condition_version,
        sql: sensSql,
        parameters: {},
        target_id: "synthetic-sqlite",
        summary: `L1前置查询 ${raw.query_sql_text}`,
        knowledge_refs: [latestSensRef],
        replaces_query_id: null,
      })
    ).exec,
    "L1 prep query",
  ).data;
  ok(
    (
      await l1Call("execute_query", {
        query_id: prepQuery.id,
        draft_version: prepQuery.draft_version,
        condition_version: prepQuery.condition_version,
        instruction_quote: l1PrepPrompt,
      })
    ).exec,
    "L1 execute prep query",
  );
  await l1Finish("L1 前置查询已提交。");
  await drainQueryNotifications(l1Cid, [prepQuery.id]);
  const prepQueryResult = ok(await h.request(`/queries/${prepQuery.id}/results`), "L1 prep query results");

  // L1 主运行轮：在同一活着的 run 中提交全部 9 个受保护写入/答复工具并保留原调用载荷。
  const l1MainPrompt = `分支${tag}L1重放验证：请明确执行新查询，请记住：偏好采用本口径，并准备个人 Skill 草稿，保存前让我核对。`;
  l1Run = await captureNextUserRun(l1Cid, l1MainPrompt);
  l1Mgr = SessionManager.inMemory("/synthetic/data-agent");
  ok(
    (
      await l1Call("update_analysis_task", {
        action: "route",
        task_id: l1Task.task_id,
        expected_version: l1Task.condition_version,
        goal: "",
        options: [],
      })
    ).exec,
    "L1 route",
  );
  ok(
    (await l1Call("read_knowledge", { items: [{ kind: "knowledge", ref: latestSensRef }] })).exec,
    "L1 read sens in main run",
  );
  ok(
    (await l1Call("get_query", { query_id: prepQuery.id, view: "rows" })).exec,
    "L1 get prep query",
  );

  const recRequestQuery = await l1Call("request_query", {
    task_id: l1Task.task_id,
    condition_version: l1Task.condition_version,
    sql: sensSql,
    parameters: {},
    target_id: "synthetic-sqlite",
    summary: `L1待重放查询 ${raw.query_sql_text}`,
    knowledge_refs: [latestSensRef],
    replaces_query_id: null,
  });
  const l1QueryData = ok(recRequestQuery.exec, "L1 request_query").data;

  const recExecuteQuery = await l1Call("execute_query", {
    query_id: l1QueryData.id,
    draft_version: l1QueryData.draft_version,
    condition_version: l1QueryData.condition_version,
    instruction_quote: l1MainPrompt,
  });
  ok(recExecuteQuery.exec, "L1 execute_query");

  const recMemory = await l1Call("manage_personal_asset", {
    action: "save_memory",
    name: `L1记忆-${tag}`,
    body: `L1带依赖记忆 ${raw.memory_text}`,
    scope: `L1范围 ${raw.memory_text}`,
    instruction_quote: l1MainPrompt,
    verified: false,
    dependencies: [latestSensRef],
  });
  ok(recMemory.exec, "L1 manage_personal_asset");

  const recProposal = await l1Call("propose_semantic_change", {
    object_id: latestSensObj.id,
    base_version: latestSensObj.version,
    entry_id: sensEntryId,
    value: `L1工具提案值 ${raw.proposal_text}`,
    reason: `L1工具提案原因 ${raw.proposal_text}`,
    evidence: [latestSensRef],
  });
  ok(recProposal.exec, "L1 propose_semantic_change");

  const recEvidence = await l1Call("save_analysis_evidence", {
    task_id: l1Task.task_id,
    condition_version: l1Task.condition_version,
    data_range: `L1依据范围 ${raw.report_text}`,
    findings: [
      {
        text: `L1依据正文 ${raw.report_text}`,
        calculation: `L1依据算法 ${raw.report_text}`,
        limitations: [],
        query_refs: [{ query_id: prepQuery.id, result_ref: prepQueryResult.result_ref, columns: ["label", "row_count"] }],
        knowledge_refs: [latestSensRef],
        figures: [],
      },
    ],
  });
  const l1EvidenceData = ok(recEvidence.exec, "L1 save_analysis_evidence").data;

  const recReport = await l1Call("save_analysis_report", {
    task_id: l1Task.task_id,
    condition_version: l1Task.condition_version,
    expected_version: null,
    title: `L1正式报告 ${raw.report_text}`,
    evidence_ids: [l1EvidenceData.evidence_id],
    charts: [],
  });
  ok(recReport.exec, "L1 save_analysis_report");

  const recSkillDraft = await l1Call("prepare_skill_draft", {
    task_id: l1Task.task_id,
    condition_version: l1Task.condition_version,
    instruction_quote: l1MainPrompt,
    evidence_ids: [l1EvidenceData.evidence_id],
    name: `L1方法草稿-${tag}`,
    body: `L1方法草稿正文 ${raw.skill_draft_text}`,
    scope: `L1方法草稿范围 ${raw.skill_draft_text}`,
    files: [{ path: "references/l1.md", content: `L1附件 ${raw.skill_draft_text}` }],
  });
  ok(recSkillDraft.exec, "L1 prepare_skill_draft");

  const recPrepareAnswer = await l1Call("prepare_analysis_answer", {
    sources: [{ query_id: prepQuery.id, result_ref: prepQueryResult.result_ref, columns: ["label", "row_count"] }],
    values: [{ name: "label_val", query_id: prepQuery.id, kind: "cell", row_index: 0, column: "label" }],
  });
  ok(recPrepareAnswer.exec, "L1 prepare_analysis_answer");

  // 兼容旧工具 present_analysis_answer：经正式 legacyAnswerRegistration 预登记后走 /internal/data/tools 执行并记录原调用。
  const presentSdkId = randomUUID();
  const presentArgs = {
    template: `L1兼容答复 {{label_val}} ${raw.assistant_output_text}`,
    sources: [{ query_id: prepQuery.id, result_ref: prepQueryResult.result_ref, columns: ["label", "row_count"] }],
    values: [{ name: "label_val", query_id: prepQuery.id, kind: "cell", row_index: 0, column: "label" }],
  };
  const presentOpId = await h.legacyAnswerRegistration(l1Run, presentSdkId, presentArgs);
  const presentInput = {
    run_id: l1Run.run_id,
    lease_epoch: l1Run.lease_epoch,
    sdk_tool_call_id: presentSdkId,
    tool_name: "present_analysis_answer",
    arguments: presentArgs,
    checkpoint: l1Cp(),
  };
  const presentExec = await h.internal("/internal/data/tools", presentInput);
  ok(presentExec, "L1 present_analysis_answer");
  const recPresentAnswer = { input: presentInput, operation_id: presentOpId, exec: presentExec };

  // HTTP POST /knowledge-proposals（目标为受保护对象、以及目标为独立文档但 evidence 引用受保护对象、以及无受保护来源对照）。
  const httpTargetProposalBody = {
    operation_id: randomUUID(),
    object_id: latestSensObj.id,
    base_version: latestSensObj.version,
    entry_id: sensEntryId,
    value: `HTTP目标草稿 ${raw.http_proposal_text}`,
    reason: `HTTP目标草稿原因 ${raw.http_proposal_text}`,
    evidence: [latestSensRef],
  };
  const httpTargetProposal = ok(
    await h.request("/knowledge-proposals", httpTargetProposalBody),
    "HTTP POST proposal target",
  );
  const httpEvidenceProposalBody = {
    operation_id: randomUUID(),
    object_id: independentDoc.id,
    base_version: independentDoc.version,
    entry_id: "body",
    value: `HTTP证据引用草稿 ${raw.http_evidence_proposal_text}`,
    reason: `HTTP证据引用原因 ${raw.http_evidence_proposal_text}`,
    evidence: [latestSensRef],
  };
  const httpEvidenceProposal = ok(
    await h.request("/knowledge-proposals", httpEvidenceProposalBody),
    "HTTP POST proposal evidence",
  );
  const httpUserProposalBody = {
    operation_id: randomUUID(),
    object_id: independentDoc.id,
    base_version: independentDoc.version,
    entry_id: "body",
    value: `HTTP用户独立草稿 ${raw.user_authored}`,
    reason: "纯独立对照草稿",
    evidence: [{ object_id: independentDoc.id, version: independentDoc.version, path: "body" }],
  };
  const httpUserProposal = ok(
    await h.request("/knowledge-proposals", httpUserProposalBody),
    "HTTP POST proposal control",
  );

  // 快照撤权前的 tool_calls 身份与 budget_scopes 账本。
  const snapshotToolCalls = () =>
    h.sql(
      `SELECT JSON_OBJECT('op',operation_id,'sdk',sdk_tool_call_id,'origin',origin_run_id,'name',tool_name,'state',state) FROM tool_calls WHERE conversation_id='${l1Cid}' ORDER BY operation_id`,
    );
  const snapshotBudget = () => ({
    scope: h.sql(
      `SELECT JSON_OBJECT('issued',issued_calls,'limit',call_limit,'streak',model_failure_streak) FROM budget_scopes WHERE id='${l1Run.budget_scope_id}'`,
    )[0],
    trial: h.sql(
      `SELECT JSON_OBJECT('allocated',allocated_calls,'reserved',reserved_micros,'spent',spent_micros) FROM model_trials WHERE id='${profile.trial_id}'`,
    )[0],
  });
  const toolCallsBeforeReplay = snapshotToolCalls();
  const budgetBeforeReplay = snapshotBudget();

  // 执行撤权 / 停用，逐一以原 operation_id / sdk_tool_call_id 重放！
  await revokeAction();

  const replayRevoked = {};
  for (const [label, rec] of [
    ["request_query", recRequestQuery],
    ["execute_query", recExecuteQuery],
    ["manage_personal_asset", recMemory],
    ["propose_semantic_change", recProposal],
    ["save_analysis_evidence", recEvidence],
    ["save_analysis_report", recReport],
    ["prepare_skill_draft", recSkillDraft],
    ["prepare_analysis_answer", recPrepareAnswer],
    ["present_analysis_answer", recPresentAnswer],
  ]) {
    const response = await h.internal("/internal/data/tools", rec.input);
    const hits = scan(response.value);
    for (const key of PROTECTED_MODEL_MARKERS) {
      assert.equal(hits[key], false, `${branchKind} L1 撤权重放 ${label} 不得泄露 ${key}`);
    }
    if (["request_query", "execute_query", "manage_personal_asset"].includes(label)) {
      assert.equal(response.status, 200);
      assert.equal(response.value.data.text_unavailable, true, `${label} 撤权重放须返回 text_unavailable`);
      assert.equal(response.value.operation_id, rec.operation_id);
    } else if (["propose_semantic_change", "prepare_analysis_answer", "present_analysis_answer"].includes(label)) {
      assert.equal(response.status, 409, `${label} 撤权重放须返回 409`);
      assert.equal(response.value.code, "stale_context", `${label} 撤权重放须返回 stale_context`);
    } else {
      // save_analysis_evidence / save_analysis_report / prepare_skill_draft 回执仅含引用身份无正文。
      assert.equal(response.status, 200);
      assert.equal(response.value.operation_id, rec.operation_id);
    }
    replayRevoked[label] = {
      status: response.status,
      code: response.value?.code ?? null,
      text_unavailable: response.value?.data?.text_unavailable ?? null,
      operation_id_preserved: response.value?.operation_id ? response.value.operation_id === rec.operation_id : true,
      protected_leaks: PROTECTED_MODEL_MARKERS.some((key) => hits[key]),
    };
  }

  // 同时核对 HTTP GET /knowledge-proposals 与 POST /knowledge-proposals 原 operation_id 重放。
  const httpProposalsListRevoked = ok(await h.request("/knowledge-proposals"), "GET proposals revoked");
  const httpTargetReplayRevoked = await h.request("/knowledge-proposals", httpTargetProposalBody);
  const httpEvidenceReplayRevoked = await h.request("/knowledge-proposals", httpEvidenceProposalBody);
  assert.ok(
    httpProposalsListRevoked.proposals.some((p) => p.id === httpUserProposal.id),
    "独立对照私人草稿始终保留",
  );
  if (branchKind === "table_revoke") {
    assert.equal(
      httpProposalsListRevoked.proposals.some((p) => p.id === httpTargetProposal.id),
      false,
      "撤表后目标为被撤表的私人草稿列表隐藏",
    );
    assert.equal(
      httpProposalsListRevoked.proposals.some((p) => p.id === httpEvidenceProposal.id),
      false,
      "撤表后 evidence 引用被撤表的私人草稿列表隐藏",
    );
    assert.equal(httpTargetReplayRevoked.status, 404);
    assert.equal(httpTargetReplayRevoked.value.code, "not_available");
    assert.equal(httpEvidenceReplayRevoked.status, 404);
    assert.equal(httpEvidenceReplayRevoked.value.code, "not_available");
    assert.equal(scan(httpTargetReplayRevoked.value).http_proposal_text, false);
    assert.equal(scan(httpEvidenceReplayRevoked.value).http_evidence_proposal_text, false);
  } else {
    // 既有已封板规则（check-disabled-document-access.mjs）：停用文档下提交人本人私人草稿保持可见。
    assert.equal(
      httpProposalsListRevoked.proposals.some((p) => p.id === httpTargetProposal.id),
      true,
      "停用文档下本人私人草稿按既定契约保持可见",
    );
    assert.equal(httpTargetReplayRevoked.status, 200);
    assert.equal(httpEvidenceReplayRevoked.status, 200);
  }

  assert.deepEqual(snapshotToolCalls(), toolCallsBeforeReplay, `${branchKind} L1 撤权重放不得改动 tool_calls 身份`);
  assert.deepEqual(snapshotBudget(), budgetBeforeReplay, `${branchKind} L1 撤权重放不得改动 budget_scopes 账本`);

  // 恢复权限 / 重新启用，验证旧回执按真实契约恢复可读且账本与操作身份保持不变：
  // - table_revoke（表版本不变）：全部 9 类工具与 HTTP 提案重放 100% 恢复可读；
  // - document_disable（停用→启用推进文档版本）：历史兼容路径（request_query/execute_query/propose_semantic_change/
  //   save_analysis_evidence/save_analysis_report/prepare_skill_draft 与 HTTP 提案）恢复可读，
  //   严格版本路径（manage_personal_asset/prepare_analysis_answer/present_analysis_answer）保持防漂移保护。
  await restoreAction();
  const strictVersionTools = new Set([
    "manage_personal_asset",
    "prepare_analysis_answer",
    "present_analysis_answer",
  ]);
  const replayRestored = {};
  for (const [label, rec] of [
    ["request_query", recRequestQuery],
    ["execute_query", recExecuteQuery],
    ["manage_personal_asset", recMemory],
    ["propose_semantic_change", recProposal],
    ["save_analysis_evidence", recEvidence],
    ["save_analysis_report", recReport],
    ["prepare_skill_draft", recSkillDraft],
    ["prepare_analysis_answer", recPrepareAnswer],
    ["present_analysis_answer", recPresentAnswer],
  ]) {
    const response = await h.internal("/internal/data/tools", rec.input);
    const hits = scan(response.value);
    if (branchKind === "document_disable" && strictVersionTools.has(label)) {
      if (label === "manage_personal_asset") {
        assert.equal(response.status, 200);
        assert.equal(response.value.data.text_unavailable, true, "文档版本推进后严格依赖记忆保持受限");
        assert.equal(hits.memory_text, false);
      } else {
        assert.equal(response.status, 409, `${label} 文档版本推进后严格答案回执保持受限`);
        assert.equal(response.value.code, "stale_context");
        assert.equal(hits.query_sql_text, false);
        assert.equal(hits.assistant_output_text, false);
      }
      replayRestored[label] = {
        status: response.status,
        code: response.value?.code ?? null,
        text_unavailable: response.value?.data?.text_unavailable ?? null,
        strict_version_guarded: true,
        hits,
      };
    } else {
      assert.equal(response.status, 200, `${branchKind} L1 恢复重放 ${label} 须返回 200: ${JSON.stringify(response.value)}`);
      assert.equal(response.value.operation_id, rec.operation_id);
      assert.notEqual(response.value.data.text_unavailable, true, `${label} 恢复后不应再为 text_unavailable`);
      replayRestored[label] = {
        status: response.status,
        operation_id_preserved: response.value.operation_id === rec.operation_id,
        hits,
      };
    }
  }
  assert.equal(replayRestored.request_query.hits.query_sql_text, true);
  assert.equal(replayRestored.execute_query.hits.query_sql_text, true);
  assert.equal(replayRestored.propose_semantic_change.hits.proposal_text, true);
  if (branchKind === "table_revoke") {
    assert.equal(replayRestored.manage_personal_asset.hits.memory_text, true);
    assert.equal(replayRestored.prepare_analysis_answer.hits.query_sql_text, true);
    assert.equal(replayRestored.present_analysis_answer.hits.assistant_output_text, true);
  }

  const httpProposalsListRestored = ok(await h.request("/knowledge-proposals"), "GET proposals restored");
  const httpTargetReplayRestored = ok(await h.request("/knowledge-proposals", httpTargetProposalBody), "POST proposal target restored");
  const httpEvidenceReplayRestored = ok(await h.request("/knowledge-proposals", httpEvidenceProposalBody), "POST proposal evidence restored");
  assert.ok(httpProposalsListRestored.proposals.some((p) => p.id === httpTargetProposal.id));
  assert.ok(httpProposalsListRestored.proposals.some((p) => p.id === httpEvidenceProposal.id));
  assert.equal(httpTargetReplayRestored.id, httpTargetProposal.id);
  assert.equal(httpEvidenceReplayRestored.id, httpEvidenceProposal.id);

  assert.deepEqual(snapshotToolCalls(), toolCallsBeforeReplay, `${branchKind} L1 恢复重放不得改动 tool_calls 身份`);
  assert.deepEqual(snapshotBudget(), budgetBeforeReplay, `${branchKind} L1 恢复重放不得改动 budget_scopes 账本`);

  if (branchKind === "document_disable") {
    // 本轮在停用前读取了旧版本文档，停用→启用推进版本后宿主在 /internal/finish 仍拒绝按旧权威提交。
    const finishRejected = await h.internal("/internal/finish", {
      run_id: l1Run.run_id,
      lease_epoch: l1Run.lease_epoch,
      commit_id: l1Run.output_id,
      final_text: "L1 幂等重放与恢复验证完成。",
      checkpoint: l1Cp(),
    });
    assert.equal(finishRejected.status, 409);
    assert.equal(finishRejected.value.code, "stale_context");
    ok(
      await h.request(`/conversations/${l1Cid}`, { operation_id: randomUUID() }, "alice", "DELETE"),
      "delete L1 stale run conversation",
    );
    h.releaseRun(l1Run.run_id);
  } else {
    await l1Finish("L1 幂等重放与恢复验证完成。");
  }

  branchReport.l1_receipt_replay = {
    revoked_tool_replays: replayRevoked,
    restored_tool_replays: Object.fromEntries(
      Object.entries(replayRestored).map(([k, v]) => [
        k,
        {
          status: v.status,
          code: v.code ?? null,
          text_unavailable: v.text_unavailable ?? null,
          strict_version_guarded: v.strict_version_guarded ?? false,
          operation_id_preserved: v.operation_id_preserved ?? true,
          restored_positive_hit: Object.values(v.hits).some(Boolean),
        },
      ]),
    ),
    http_proposals_revoked: {
      target_listed: httpProposalsListRevoked.proposals.some((p) => p.id === httpTargetProposal.id),
      evidence_listed: httpProposalsListRevoked.proposals.some((p) => p.id === httpEvidenceProposal.id),
      control_listed: httpProposalsListRevoked.proposals.some((p) => p.id === httpUserProposal.id),
      target_post_replay_status: httpTargetReplayRevoked.status,
      target_post_replay_code: httpTargetReplayRevoked.value?.code ?? null,
      evidence_post_replay_status: httpEvidenceReplayRevoked.status,
      evidence_post_replay_code: httpEvidenceReplayRevoked.value?.code ?? null,
    },
    http_proposals_restored: {
      target_listed: httpProposalsListRestored.proposals.some((p) => p.id === httpTargetProposal.id),
      evidence_listed: httpProposalsListRestored.proposals.some((p) => p.id === httpEvidenceProposal.id),
      target_post_replay_id_preserved: httpTargetReplayRestored.id === httpTargetProposal.id,
      evidence_post_replay_id_preserved: httpEvidenceReplayRestored.id === httpEvidenceProposal.id,
    },
    tool_calls_identity_preserved: true,
    budget_ledger_preserved: true,
  };
  checks.push(
    branchKind === "table_revoke"
      ? `${branchKind} L1 全部 9 类工具与 HTTP 私人草稿原 operation_id 幂等重放通过：撤权期零泄露、账本与操作身份不变，恢复表读权后全量恢复可读`
      : `${branchKind} L1 全部 9 类工具与 HTTP 私人草稿原 operation_id 幂等重放通过：停用期零泄露、账本与操作身份不变；重新启用推进文档版本后，历史来源/查询/报告/待确认方法/提案等路径恢复可读，3 个严格精确版本绑定工具（manage_personal_asset / prepare_analysis_answer / present_analysis_answer）按防漂移契约继续保持 text_unavailable / 409 stale_context`,
  );

  return branchReport;
}

const summary = {
  observed_at: new Date().toISOString(),
  passed: false,
  officialRequests: 0,
  localProtocolProviderCalls: 0,
  branches: {},
  checks,
  screenshots,
  pageErrors,
};

try {
  summary.branches.document_disable = await runBranch("document_disable");
  summary.branches.table_revoke = await runBranch("table_revoke");

  assert.deepEqual(pageErrors, [], `browser page errors: ${JSON.stringify(pageErrors)}`);
  const trialLedger = h.sql(
    `SELECT JSON_OBJECT('allocated_calls',allocated_calls,'reserved_micros',reserved_micros) FROM model_trials WHERE id='${profile.trial_id}'`,
  )[0];
  const maintenanceCalls = h.sql(
    "SELECT JSON_OBJECT('n',COUNT(*)) FROM maintenance_model_calls",
  )[0].n;
  assert.equal(trialLedger.allocated_calls, totalProviderCalls, "本地协议调用次数须与账本完全一致");
  assert.equal(Number(trialLedger.reserved_micros), 0, "所有本地协议调用须全部结算无残留预留");
  assert.equal(maintenanceCalls, 0);

  summary.localProtocolProviderCalls = totalProviderCalls;
  summary.modelLedgerProof = {
    provider_endpoint_loopback_only: true,
    pi_offline: h.env.PI_OFFLINE,
    trial_allocated_calls: trialLedger.allocated_calls,
    trial_reserved_micros: Number(trialLedger.reserved_micros),
    maintenance_model_calls: maintenanceCalls,
    officialRequests: 0,
  };
  passed = true;
  summary.passed = true;
} finally {
  for (const [key, value] of Object.entries(previousEnv)) {
    if (value === undefined) delete process.env[key];
    else process.env[key] = value;
  }
  await writeFile(`${outDir}/result.json`, JSON.stringify(summary, null, 2) + "\n");
  await browser.close().catch(() => {});
  await h.close();
  await new Promise((resolve) => provider.close(resolve));
  console.log(
    JSON.stringify({
      passed,
      checksCount: checks.length,
      localProtocolProviderCalls: totalProviderCalls,
      officialRequests: 0,
      screenshotsCount: screenshots.length,
      pageErrorsCount: pageErrors.length,
      outDir,
    }),
  );
  if (!passed) process.exitCode = 1;
}
