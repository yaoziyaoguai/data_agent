import assert from "node:assert/strict";
import { randomBytes, randomUUID } from "node:crypto";
import { mkdir, writeFile } from "node:fs/promises";
import { harness, until } from "./harness.mjs";

const userTokens = {
  alice: randomBytes(32).toString("hex"),
  bob: randomBytes(32).toString("hex"),
  carol: randomBytes(32).toString("hex"),
  dave: randomBytes(32).toString("hex"),
};
const devIdentities = Object.fromEntries(
  Object.entries(userTokens).map(([user, token]) => [token, user]),
);

const h = await harness({
  capture: true,
  startWorker: false,
  startupTimeout: 120000,
  env: {
    DATA_AGENT_DEV_IDENTITIES: JSON.stringify(devIdentities),
  },
});

const checks = [];
const command = () => ({ operation_id: randomUUID() });

async function api(path, body, user = "alice", method = body === undefined ? "GET" : "POST") {
  const response = await fetch(h.env.DATA_AGENT_API_URL + path, {
    method,
    headers: {
      authorization: "Bearer " + userTokens[user],
      "content-type": "application/json",
    },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const text = await response.text();
  return { status: response.status, value: text ? JSON.parse(text) : null };
}

async function ok(path, body, user = "alice", method = body === undefined ? "GET" : "POST") {
  const result = await api(path, body, user, method);
  assert.equal(result.status, 200, JSON.stringify({ path, user, method, ...result }));
  return result.value;
}

async function expectError(path, expectedStatus, expectedCode, user, body, method) {
  const result = await api(path, body, user, method);
  assert.equal(result.status, expectedStatus, JSON.stringify({ path, user, ...result }));
  if (expectedCode) assert.equal(result.value?.code, expectedCode, JSON.stringify({ path, user, ...result }));
  return result.value;
}

async function setTableRights(tableReaders) {
  const response = await fetch(h.env.DATA_AGENT_PLATFORM_URL + "/permissions", {
    method: "POST",
    headers: {
      authorization: "Bearer " + h.env.DATA_AGENT_INTERNAL_TOKEN,
      "content-type": "application/json",
    },
    body: JSON.stringify({ space_id: "demo", denied_query_users: [], table_readers: tableReaders }),
  });
  assert.equal(response.status, 200, await response.text());
}

async function syncPlatformOwners() {
  const catalogResponse = await fetch(h.env.DATA_AGENT_PLATFORM_URL + "/catalog", {
    method: "POST",
    headers: {
      authorization: "Bearer " + h.env.DATA_AGENT_INTERNAL_TOKEN,
      "content-type": "application/json",
    },
    body: JSON.stringify({ limit: 50 }),
  });
  assert.equal(catalogResponse.status, 200);
  const catalog = await catalogResponse.json();
  const tables = catalog.tables.map((table) => ({
    ...table,
    platform_version: String(Number(table.platform_version) + 1),
    maintainer_id:
      table.name === "demo_order_detail"
        ? "bob"
        : table.name === "raw_payments"
          ? "carol"
          : "alice",
  }));
  await writeFile(
    h.directory + "/platform/catalog.json",
    JSON.stringify({ source_namespace: catalog.source_namespace, tables }),
  );
  await h.resumeSourceSyncWorker();
  const accepted = await api("/source-syncs", command(), "alice", "POST");
  assert.equal(accepted.status, 202, JSON.stringify(accepted));
  const terminal = await until(async () => {
    const progress = await ok(accepted.value.status_url, undefined, "alice");
    return ["completed", "failed"].includes(progress.status) ? progress : false;
  }, "source sync completion", 120000);
  assert.equal(terminal.status, "completed", JSON.stringify(terminal));
}

async function collectAllPages(basePath, user) {
  const objects = [];
  const pageSizes = [];
  let afterId = null;
  for (;;) {
    const sep = basePath.includes("?") ? "&" : "?";
    const path = afterId ? `${basePath}${sep}after_id=${encodeURIComponent(afterId)}` : basePath;
    const page = await ok(path, undefined, user);
    pageSizes.push(page.objects.length);
    objects.push(...page.objects);
    if (page.next_after_id === null) break;
    assert.equal(page.objects.length, 100, `cursor page before next_after_id must stay full: ${path}`);
    afterId = page.next_after_id;
  }
  return { objects, pageSizes };
}

try {
  // 1. 认证四角色基线：super_maintainer(alice)、目标负责人(bob)、他对象负责人(carol)、纯普通成员(dave)。
  await syncPlatformOwners();
  assert.deepEqual(await ok("/semantic-access", undefined, "alice"), {
    can_admin: true,
    can_create: true,
    highest_role: "super_maintainer",
  });
  assert.deepEqual(await ok("/semantic-access", undefined, "bob"), {
    can_admin: false,
    can_create: true,
    highest_role: "maintainer",
  });
  assert.deepEqual(await ok("/semantic-access", undefined, "carol"), {
    can_admin: false,
    can_create: true,
    highest_role: "maintainer",
  });
  assert.deepEqual(await ok("/semantic-access", undefined, "dave"), {
    can_admin: false,
    can_create: false,
    highest_role: "user",
  });
  checks.push("四类真实认证角色初始化与 /semantic-access 角色分化核对通过");

  // 2. 构造启用对照文档、停用指标、目标停用文档（含历史版本与子对象）、他人停用文档、超管恢复用文档。
  const prefix = "合成停用文档权限" + randomUUID().slice(0, 8);
  const enabledV1 = "ENABLED_DOC_V1_" + randomUUID();
  const enabledV2 = "ENABLED_DOC_V2_" + randomUUID();
  const metricV1 = "METRIC_V1_" + randomUUID();
  const metricV2 = "METRIC_V2_" + randomUUID();
  const targetV1 = "TARGET_DOC_V1_SECRET_" + randomUUID();
  const targetV2 = "TARGET_DOC_V2_SECRET_" + randomUUID();
  const otherSecret = "OTHER_DOC_SECRET_" + randomUUID();
  const superRestoreSecret = "SUPER_RESTORE_SECRET_" + randomUUID();
  const privateDraftNote = "DAVE_PRIVATE_DRAFT_" + randomUUID();

  let docEnabled = await ok(
    "/knowledge",
    {
      ...command(),
      kind: "document",
      name: `${prefix}-启用文档`,
      body: enabledV1,
      related_ids: ["table-demo_order_detail"],
    },
    "bob",
  );
  docEnabled = await ok(
    `/knowledge/${docEnabled.id}`,
    { ...command(), expected_version: docEnabled.version, entry_id: "body", value: enabledV2 },
    "bob",
    "PATCH",
  );

  let metricDisabled = await ok(
    "/knowledge",
    {
      ...command(),
      kind: "metric",
      name: `${prefix}-停用指标`,
      body: metricV1,
      related_ids: ["table-demo_order_detail"],
    },
    "bob",
  );
  metricDisabled = await ok(
    `/knowledge/${metricDisabled.id}`,
    {
      ...command(),
      expected_version: metricDisabled.version,
      entry_id: metricDisabled.entries[0].entry_id,
      value: metricV2,
    },
    "bob",
    "PATCH",
  );

  let docTarget = await ok(
    "/knowledge",
    {
      ...command(),
      kind: "document",
      name: `${prefix}-目标文档`,
      body: targetV1,
      related_ids: ["table-demo_order_detail"],
    },
    "bob",
  );
  docTarget = await ok(
    `/knowledge/${docTarget.id}`,
    { ...command(), expected_version: docTarget.version, entry_id: "body", value: targetV2 },
    "bob",
    "PATCH",
  );

  const childTerm = await ok(
    "/knowledge",
    {
      ...command(),
      kind: "term",
      name: `${prefix}-子术语`,
      body: "关联到目标文档的公开术语",
      related_ids: [docTarget.id],
    },
    "bob",
  );

  let docOther = await ok(
    "/knowledge",
    {
      ...command(),
      kind: "document",
      name: `${prefix}-他人物件`,
      body: otherSecret,
      related_ids: ["table-raw_payments"],
    },
    "carol",
  );

  let docSuperRestore = await ok(
    "/knowledge",
    {
      ...command(),
      kind: "document",
      name: `${prefix}-超管恢复文档`,
      body: superRestoreSecret,
      related_ids: ["table-demo_order_detail"],
    },
    "bob",
  );

  // 停用前：dave 与 carol 针对 docTarget 提交纠错并保存回执用原指令，dave 另保存私人草稿与指标纠错。
  const daveDocSubmitInput = {
    ...command(),
    object_id: docTarget.id,
    base_version: docTarget.version,
    entry_id: "body",
    value: "普通成员建议修改目标文档",
    reason: "验证停用后纠错原文不泄露",
    evidence: [{ object_id: docTarget.id, version: docTarget.version, path: "body" }],
    share_confirmed: true,
  };
  let corrDocDave = await ok("/semantic-corrections", daveDocSubmitInput, "dave");
  assert.equal(corrDocDave.original_value, targetV2);

  const daveDocReviseInput = {
    ...command(),
    expected_revision: corrDocDave.revision,
    object_id: docTarget.id,
    base_version: docTarget.version,
    entry_id: "body",
    value: "普通成员修订后的纠错建议",
    reason: "验证停用后修订幂等回执不泄露",
    evidence: [{ object_id: docTarget.id, version: docTarget.version, path: "body" }],
    share_confirmed: true,
  };
  corrDocDave = await ok(`/semantic-corrections/${corrDocDave.id}`, daveDocReviseInput, "dave", "PATCH");
  assert.equal(corrDocDave.original_value, targetV2);

  const corrDocCarol = await ok(
    "/semantic-corrections",
    {
      ...command(),
      object_id: docTarget.id,
      base_version: docTarget.version,
      entry_id: "body",
      value: "他对象负责人建议修改目标文档",
      reason: "验证他对象维护者停用后无权读他人文档纠错",
      evidence: [{ object_id: docTarget.id, version: docTarget.version, path: "body" }],
      share_confirmed: true,
    },
    "carol",
  );
  assert.equal(corrDocCarol.original_value, targetV2);

  const corrMetricDave = await ok(
    "/semantic-corrections",
    {
      ...command(),
      object_id: metricDisabled.id,
      base_version: metricDisabled.version,
      entry_id: metricDisabled.entries[0].entry_id,
      value: "普通成员建议修改指标",
      reason: "验证停用指标纠错保持可读",
      evidence: [
        {
          object_id: metricDisabled.id,
          version: metricDisabled.version,
          path: metricDisabled.entries[0].entry_id,
        },
      ],
      share_confirmed: true,
    },
    "dave",
  );
  assert.equal(corrMetricDave.original_value, metricV2);

  const davePrivateDraft = await ok(
    "/knowledge-proposals",
    {
      ...command(),
      object_id: docTarget.id,
      base_version: docTarget.version,
      entry_id: "body",
      value: privateDraftNote,
      reason: "验证单独保存的私人草稿不受影响",
      evidence: [{ object_id: docTarget.id, version: docTarget.version, path: "body" }],
    },
    "dave",
  );
  assert.equal(davePrivateDraft.value, privateDraftNote);

  // 执行停用。
  metricDisabled = await ok(`/knowledge/${metricDisabled.id}/disable`, { ...command(), expected_version: metricDisabled.version }, "bob");
  docTarget = await ok(`/knowledge/${docTarget.id}/disable`, { ...command(), expected_version: docTarget.version }, "bob");
  docOther = await ok(`/knowledge/${docOther.id}/disable`, { ...command(), expected_version: docOther.version }, "carol");
  docSuperRestore = await ok(`/knowledge/${docSuperRestore.id}/disable`, { ...command(), expected_version: docSuperRestore.version }, "bob");

  // 3. 启用对照 + 历史版本 + 停用指标语义保留。
  for (const role of ["dave", "carol", "bob", "alice"]) {
    const enabledHead = await ok(`/knowledge/${docEnabled.id}`, undefined, role);
    assert.equal(enabledHead.entries.find((e) => e.entry_id === "body").effective_value, enabledV2);
    const enabledHist = await ok(`/knowledge/${docEnabled.id}?version=1`, undefined, role);
    assert.equal(enabledHist.entries.find((e) => e.entry_id === "body").effective_value, enabledV1);
    const enabledDoc = await ok(`/knowledge/${docEnabled.id}/document`, undefined, role);
    assert.equal(enabledDoc.body, enabledV2);

    const metricHead = await ok(`/knowledge/${metricDisabled.id}`, undefined, role);
    assert.equal(metricHead.state, "disabled");
    assert.equal(metricHead.entries[0].effective_value, metricV2);
    const metricHist = await ok(`/knowledge/${metricDisabled.id}?version=1`, undefined, role);
    assert.equal(metricHist.entries[0].effective_value, metricV1);
  }
  checks.push("启用文档当前/历史版本与停用指标当前/历史版本对全部四角色保持原可读语义");

  // 4. 停用文档单对象/历史版本/整篇/无权父目标：普通成员与他对象维护者均 404 not_available；负责人与超管 200。
  for (const unauthorized of ["dave", "carol"]) {
    await expectError(`/knowledge/${docTarget.id}`, 404, "not_available", unauthorized);
    await expectError(`/knowledge/${docTarget.id}?version=1`, 404, "not_available", unauthorized);
    await expectError(`/knowledge/${docTarget.id}?version=2`, 404, "not_available", unauthorized);
    await expectError(`/knowledge/${docTarget.id}/document`, 404, "not_available", unauthorized);
    await expectError(`/knowledge?related_id=${encodeURIComponent(docTarget.id)}`, 404, "not_available", unauthorized);
  }
  await expectError(`/knowledge/${docOther.id}`, 404, "not_available", "dave");
  await expectError(`/knowledge/${docOther.id}`, 404, "not_available", "bob");
  assert.equal(
    (await ok(`/knowledge/${docOther.id}`, undefined, "carol")).entries.find((e) => e.entry_id === "body")
      .effective_value,
    otherSecret,
  );
  assert.equal((await ok(`/knowledge/${docOther.id}/document`, undefined, "carol")).body, otherSecret);

  for (const authorized of ["bob", "alice"]) {
    const head = await ok(`/knowledge/${docTarget.id}`, undefined, authorized);
    assert.equal(head.state, "disabled");
    assert.equal(head.entries.find((e) => e.entry_id === "body").effective_value, targetV2);
    const hist = await ok(`/knowledge/${docTarget.id}?version=1`, undefined, authorized);
    assert.equal(hist.entries.find((e) => e.entry_id === "body").effective_value, targetV1);
    const full = await ok(`/knowledge/${docTarget.id}/document`, undefined, authorized);
    assert.equal(full.body, targetV2);
    assert.equal(full.can_edit, true);
    const children = await ok(`/knowledge?related_id=${encodeURIComponent(docTarget.id)}`, undefined, authorized);
    assert.deepEqual(children.objects.map((o) => o.id), [childTerm.id]);
  }
  // 纯元数据维护影响查询不另封。
  await ok(
    `/knowledge/${docTarget.id}/maintenance-impact?expected_version=${encodeURIComponent(docTarget.version)}&kind=knowledge`,
    undefined,
    "dave",
  );
  checks.push("停用文档当前/历史/整篇/无权父目标对普通成员和他对象维护者返回 404 not_available，负责人与超管可读，纯元数据 impact 不封");

  // 5. 目录/默认/关联列表按角色精准过滤且响应体零泄露停用正文。
  const queryParam = encodeURIComponent(prefix);
  const expectedAllIds = {
    dave: [docEnabled.id, metricDisabled.id, childTerm.id].sort(),
    carol: [docEnabled.id, metricDisabled.id, childTerm.id, docOther.id].sort(),
    bob: [docEnabled.id, metricDisabled.id, childTerm.id, docTarget.id, docSuperRestore.id].sort(),
    alice: [docEnabled.id, metricDisabled.id, childTerm.id, docTarget.id, docOther.id, docSuperRestore.id].sort(),
  };
  for (const role of ["dave", "carol", "bob", "alice"]) {
    const dirAll = await ok(`/knowledge?directory=all&q=${queryParam}`, undefined, role);
    assert.deepEqual(dirAll.objects.map((o) => o.id).sort(), expectedAllIds[role], `directory=all ${role}`);
    const dirGrouped = await ok(`/knowledge?directory=all&directory_view=grouped&q=${queryParam}`, undefined, role);
    assert.deepEqual(dirGrouped.objects.map((o) => o.id).sort(), expectedAllIds[role], `directory=all grouped ${role}`);
    const serialized = JSON.stringify(dirAll);
    if (role === "dave" || role === "carol") assert.ok(!serialized.includes(targetV2), `leak targetV2 to ${role}`);
    if (role === "dave" || role === "bob") assert.ok(!serialized.includes(otherSecret), `leak otherSecret to ${role}`);
  }

  assert.deepEqual(
    (await ok(`/knowledge?directory=all&state=disabled&q=${queryParam}`, undefined, "dave")).objects.map((o) => o.id),
    [metricDisabled.id],
  );
  assert.deepEqual(
    (await ok(`/knowledge?directory=all&state=disabled&q=${queryParam}`, undefined, "carol")).objects.map((o) => o.id).sort(),
    [metricDisabled.id, docOther.id].sort(),
  );
  assert.deepEqual(
    (await ok(`/knowledge?directory=maintained&state=disabled&q=${queryParam}`, undefined, "dave")).objects,
    [],
  );
  assert.deepEqual(
    (await ok(`/knowledge?directory=maintained&state=disabled&q=${queryParam}`, undefined, "carol")).objects.map((o) => o.id),
    [docOther.id],
  );
  assert.deepEqual(
    (await ok(`/knowledge?directory=maintained&state=disabled&q=${queryParam}`, undefined, "bob")).objects.map((o) => o.id).sort(),
    [metricDisabled.id, docTarget.id, docSuperRestore.id].sort(),
  );

  // 表关联列表与默认分页列表。
  for (const unauthorized of ["dave", "carol"]) {
    const tableRelated = await ok("/knowledge?related_id=table-demo_order_detail", undefined, unauthorized);
    const ids = tableRelated.objects.map((o) => o.id);
    assert.ok(ids.includes(docEnabled.id) && ids.includes(metricDisabled.id));
    assert.ok(!ids.includes(docTarget.id) && !ids.includes(docSuperRestore.id));
    assert.ok(!JSON.stringify(tableRelated).includes(targetV2));
  }
  for (const authorized of ["bob", "alice"]) {
    const tableRelated = await ok("/knowledge?related_id=table-demo_order_detail", undefined, authorized);
    const ids = tableRelated.objects.map((o) => o.id);
    assert.ok(ids.includes(docTarget.id) && ids.includes(docSuperRestore.id));
  }
  checks.push("目录 all/maintained/grouped/state=disabled 与表关联列表严格按角色过滤，停用正文零下发");

  // 6. SQL 先过滤分页校验：超百条数据跨页不缺页，同时覆盖 Maintained([]) 与 Maintained(non-empty) 与 All。
  const pagePrefix = "合成停用分页" + randomUUID().slice(0, 8);
  const enabledPageIds = [];
  const bobDisabledPageIds = [];
  for (let i = 0; i < 102; i++) {
    const item = await ok(
      "/knowledge",
      { ...command(), kind: "metric", name: `${pagePrefix}-E-${String(i).padStart(3, "0")}`, body: `公开分页项-${i}`, related_ids: [] },
      "bob",
    );
    enabledPageIds.push(item.id);
  }
  for (let i = 0; i < 6; i++) {
    const doc = await ok(
      "/knowledge",
      { ...command(), kind: "document", name: `${pagePrefix}-BD-${i}`, body: `BOB_DISABLED_PAGE_${i}`, related_ids: [] },
      "bob",
    );
    await ok(`/knowledge/${doc.id}/disable`, { ...command(), expected_version: doc.version }, "bob");
    bobDisabledPageIds.push(doc.id);
  }
  const carolDisabledPageDoc = await ok(
    "/knowledge",
    { ...command(), kind: "document", name: `${pagePrefix}-CD-0`, body: "CAROL_DISABLED_PAGE_0", related_ids: [] },
    "carol",
  );
  await ok(`/knowledge/${carolDisabledPageDoc.id}/disable`, { ...command(), expected_version: carolDisabledPageDoc.version }, "carol");

  const daveDirPages = await collectAllPages(`/knowledge?directory=all&q=${encodeURIComponent(pagePrefix)}`, "dave");
  assert.deepEqual(daveDirPages.pageSizes, [100, 2]);
  assert.deepEqual(daveDirPages.objects.map((o) => o.id).sort(), [...enabledPageIds].sort());

  const carolDirPages = await collectAllPages(`/knowledge?directory=all&q=${encodeURIComponent(pagePrefix)}`, "carol");
  assert.deepEqual(carolDirPages.pageSizes, [100, 3]);
  assert.deepEqual(
    carolDirPages.objects.map((o) => o.id).sort(),
    [...enabledPageIds, carolDisabledPageDoc.id].sort(),
  );

  const bobDirPages = await collectAllPages(`/knowledge?directory=all&q=${encodeURIComponent(pagePrefix)}`, "bob");
  assert.deepEqual(bobDirPages.pageSizes, [100, 8]);
  assert.deepEqual(
    bobDirPages.objects.map((o) => o.id).sort(),
    [...enabledPageIds, ...bobDisabledPageIds].sort(),
  );

  const aliceDirPages = await collectAllPages(`/knowledge?directory=all&q=${encodeURIComponent(pagePrefix)}`, "alice");
  assert.deepEqual(aliceDirPages.pageSizes, [100, 9]);
  assert.deepEqual(
    aliceDirPages.objects.map((o) => o.id).sort(),
    [...enabledPageIds, ...bobDisabledPageIds, carolDisabledPageDoc.id].sort(),
  );

  // 默认 GET /knowledge 跨页同样遵循 SQL 先过滤。
  const daveDefaultPages = await collectAllPages("/knowledge", "dave");
  const daveDefaultIds = new Set(daveDefaultPages.objects.map((o) => o.id));
  assert.ok(!daveDefaultIds.has(docTarget.id) && !daveDefaultIds.has(docOther.id) && !daveDefaultIds.has(carolDisabledPageDoc.id));
  for (const id of bobDisabledPageIds) assert.ok(!daveDefaultIds.has(id));
  assert.ok(daveDefaultIds.has(docEnabled.id) && daveDefaultIds.has(metricDisabled.id));
  checks.push("目录与默认列表 SQL 先过滤再 LIMIT 分页准确无缩页，覆盖空维护集/非空维护集/超管");

  // 7. 纠错 original_value 在停用时屏蔽普通人/他对象维护者的列表、详情与幂等回执，保留私人草稿。
  const daveCorrList = await ok("/semantic-corrections", undefined, "dave");
  assert.ok(!daveCorrList.corrections.some((c) => c.id === corrDocDave.id));
  assert.ok(daveCorrList.corrections.some((c) => c.id === corrMetricDave.id));
  assert.ok(!JSON.stringify(daveCorrList).includes(targetV2));
  await expectError(`/semantic-corrections/${corrDocDave.id}`, 404, "not_available", "dave");
  await expectError("/semantic-corrections", 404, "not_available", "dave", daveDocSubmitInput, "POST");
  await expectError(`/semantic-corrections/${corrDocDave.id}`, 404, "not_available", "dave", daveDocReviseInput, "PATCH");
  assert.equal((await ok(`/semantic-corrections/${corrMetricDave.id}`, undefined, "dave")).original_value, metricV2);

  const carolCorrList = await ok("/semantic-corrections", undefined, "carol");
  assert.ok(!carolCorrList.corrections.some((c) => c.id === corrDocCarol.id));
  assert.ok(!JSON.stringify(carolCorrList).includes(targetV2));
  await expectError(`/semantic-corrections/${corrDocCarol.id}`, 404, "not_available", "carol");

  for (const authorized of ["bob", "alice"]) {
    const list = await ok("/semantic-corrections", undefined, authorized);
    assert.ok(list.corrections.some((c) => c.id === corrDocDave.id && c.original_value === targetV2));
    assert.equal((await ok(`/semantic-corrections/${corrDocDave.id}`, undefined, authorized)).original_value, targetV2);
  }

  const daveProposals = await ok("/knowledge-proposals", undefined, "dave");
  assert.ok(daveProposals.proposals.some((p) => p.id === davePrivateDraft.id && p.value === privateDraftNote));
  checks.push("停用文档的纠错列表/详情/提交与修订幂等回执对无权者彻底屏蔽 original_value，私人草稿保持原样");

  // 8. 多章同源文档（未编辑 + 已编辑）：部分章节停用后允许的启用章可读，body/parts/导言均不夹带被排除正文，保留完整集编辑与平台表权限相交。
  const guide1Head = await ok("/knowledge/document-guide-1", undefined, "alice");
  await ok(
    "/knowledge/document-guide-1/maintainer",
    { ...command(), expected_version: guide1Head.maintenance.version, maintainer_id: "bob" },
    "alice",
  );
  const guide3Head = await ok("/knowledge/document-guide-3", undefined, "alice");
  const guide1Disabled = await ok("/knowledge/document-guide-1/disable", { ...command(), expected_version: guide1Head.version }, "bob");
  const guide3Disabled = await ok("/knowledge/document-guide-3/disable", { ...command(), expected_version: guide3Head.version }, "alice");

  const guidePreambleMarker = "本说明、表、SQL 和数据全部由项目自行构造";
  const guide1Snippet = "2026-02-04 00:00:00 UTC";
  const guide3Snippet = "一个订单行可能有多次付款或退款";

  // 8a. 未编辑多章。
  for (const unauthorized of ["dave", "carol"]) {
    await expectError("/knowledge/document-guide-1/document", 404, "not_available", unauthorized);
    await expectError("/knowledge/document-guide-3/document", 404, "not_available", unauthorized);
    const partial = await ok("/knowledge/document-guide-2/document", undefined, unauthorized);
    assert.deepEqual(
      partial.parts.map((p) => p.id),
      [
        "document-guide-2",
        "document-guide-4",
        "document-guide-5",
        "document-guide-6",
        "document-guide-7",
        "document-guide-8",
      ],
    );
    assert.equal(partial.can_edit, false);
    assert.notEqual(partial.title, "虚构零售业务说明");
    assert.ok(!partial.body.includes(guidePreambleMarker), "unedited partial doc must omit preamble");
    assert.ok(!partial.body.includes(guide1Snippet), "must exclude disabled chapter 1");
    assert.ok(!partial.body.includes(guide3Snippet), "must exclude disabled chapter 3");
    assert.ok(partial.body.includes("主键是 `(order_id, line_id)`"));
  }
  await expectError("/knowledge/document-guide-3/document", 404, "not_available", "bob");
  const bobGuide = await ok("/knowledge/document-guide-1/document", undefined, "bob");
  assert.deepEqual(
    bobGuide.parts.map((p) => p.id),
    [
      "document-guide-1",
      "document-guide-2",
      "document-guide-4",
      "document-guide-5",
      "document-guide-6",
      "document-guide-7",
      "document-guide-8",
    ],
  );
  assert.equal(bobGuide.can_edit, false);
  assert.ok(!bobGuide.body.includes(guidePreambleMarker));
  assert.ok(bobGuide.body.includes(guide1Snippet));
  assert.ok(!bobGuide.body.includes(guide3Snippet));

  const aliceGuide = await ok("/knowledge/document-guide-1/document", undefined, "alice");
  assert.equal(aliceGuide.parts.length, 8);
  assert.equal(aliceGuide.can_edit, true);
  assert.equal(aliceGuide.title, "虚构零售业务说明");
  assert.ok(aliceGuide.body.includes(guidePreambleMarker));

  // 8b. 平台表权限与停用文档维护权相交：撤掉 bob 和 alice 的 demo_order_detail 表读权后，即便有维护权/超管权也 404。
  await setTableRights({ bob: ["raw_payments"], alice: ["raw_payments"] });
  await expectError("/knowledge/document-guide-1", 404, "not_available", "bob");
  await expectError("/knowledge/document-guide-1/document", 404, "not_available", "bob");
  await expectError("/knowledge/document-guide-1", 404, "not_available", "alice");
  await expectError("/knowledge/document-guide-1/document", 404, "not_available", "alice");
  await setTableRights({});
  assert.equal((await ok("/knowledge/document-guide-1", undefined, "bob")).id, "document-guide-1");

  // 8c. 已编辑多章（edited == true）+ 完整集编辑约束保留。
  const editedPreamble = "EDITED_PREAMBLE_SECRET_" + randomUUID();
  const editedCh1 = "EDITED_CH1_SECRET_" + randomUUID();
  const editedCh2 = "EDITED_CH2_PUBLIC_" + randomUUID();
  const editedCh3 = "EDITED_CH3_SECRET_" + randomUUID();
  const editedBody = [
    "# 合成多章整篇标题",
    "",
    editedPreamble,
    "",
    `## 1. 本样例回答什么\n\n${editedCh1}`,
    `## 2. 一行代表什么\n\n${editedCh2}`,
    `## 3. 上游与加工\n\n${editedCh3}`,
    "## 4. 字段说明\n\n第四章公开正文",
    "## 5. 三个示例指标\n\n第五章公开正文",
    "## 6. 可填写与可推断的范围\n\n第六章公开正文",
    "## 7. 样例覆盖及边界\n\n第七章公开正文",
    "## 8. 作为 Agent 知识使用\n\n第八章公开正文",
  ].join("\n\n");

  const davePartialBeforeEdit = await ok("/knowledge/document-guide-2/document", undefined, "dave");
  await expectError(
    "/knowledge/document-guide-2/document",
    409,
    "version_conflict",
    "dave",
    {
      ...command(),
      parts: davePartialBeforeEdit.parts.map((p) => ({ id: p.id, expected_version: p.version })),
      body: "试图局部覆盖整篇",
    },
    "PATCH",
  );
  await expectError(
    "/knowledge/document-guide-1/document",
    403,
    "forbidden",
    "bob",
    {
      ...command(),
      parts: aliceGuide.parts.map((p) => ({ id: p.id, expected_version: p.version })),
      body: editedBody,
    },
    "PATCH",
  );

  const editedFull = await ok(
    "/knowledge/document-guide-1/document",
    {
      ...command(),
      parts: aliceGuide.parts.map((p) => ({ id: p.id, expected_version: p.version })),
      body: editedBody,
    },
    "alice",
    "PATCH",
  );
  assert.equal(editedFull.parts.length, 8);
  assert.equal(editedFull.can_edit, true);

  await expectError("/knowledge/document-guide-1/document", 404, "not_available", "dave");
  const daveEditedPartial = await ok("/knowledge/document-guide-2/document", undefined, "dave");
  assert.equal(daveEditedPartial.can_edit, false);
  assert.deepEqual(
    daveEditedPartial.parts.map((p) => p.id),
    [
      "document-guide-2",
      "document-guide-4",
      "document-guide-5",
      "document-guide-6",
      "document-guide-7",
      "document-guide-8",
    ],
  );
  assert.ok(daveEditedPartial.body.includes(editedCh2));
  assert.ok(!daveEditedPartial.body.includes(editedPreamble), "edited disabled ch1 preamble must not leak");
  assert.ok(!daveEditedPartial.body.includes(editedCh1), "edited disabled ch1 body must not leak");
  assert.ok(!daveEditedPartial.body.includes(editedCh3), "edited disabled ch3 body must not leak");

  const bobEditedPartial = await ok("/knowledge/document-guide-1/document", undefined, "bob");
  assert.equal(bobEditedPartial.can_edit, false);
  assert.ok(bobEditedPartial.body.includes(editedCh1));
  assert.ok(bobEditedPartial.body.includes(editedCh2));
  assert.ok(!bobEditedPartial.body.includes(editedCh3));

  // 8d. 多章恢复：bob 恢复第1章，alice 恢复第3章，dave 恢复完整 8 章可见。
  const guide1AfterEdit = editedFull.parts.find((p) => p.id === "document-guide-1");
  const guide3AfterEdit = editedFull.parts.find((p) => p.id === "document-guide-3");
  assert.ok(guide1AfterEdit.version !== guide1Disabled.version || guide1AfterEdit.state === "disabled");
  assert.ok(guide3AfterEdit.version !== guide3Disabled.version || guide3AfterEdit.state === "disabled");
  await ok("/knowledge/document-guide-1/enable", { ...command(), expected_version: guide1AfterEdit.version }, "bob");
  await ok("/knowledge/document-guide-3/enable", { ...command(), expected_version: guide3AfterEdit.version }, "alice");
  const daveGuideRestored = await ok("/knowledge/document-guide-1/document", undefined, "dave");
  assert.equal(daveGuideRestored.parts.length, 8);
  assert.ok(daveGuideRestored.body.includes(editedCh1) && daveGuideRestored.body.includes(editedCh3));
  checks.push("多章同源文档未编辑/已编辑局部可见、导言零泄露、完整集编辑约束、平台表范围相交与恢复全部通过");

  // 9. 两个有权人分别恢复：普通成员/他对象维护者启用 403；非超管负责人(bob)恢复 docTarget，超管(alice)恢复 docSuperRestore。
  for (const unauthorized of ["dave", "carol"]) {
    await expectError(`/knowledge/${docTarget.id}/enable`, 403, "forbidden", unauthorized, {
      ...command(),
      expected_version: docTarget.version,
    });
    await expectError(`/knowledge/${docSuperRestore.id}/enable`, 403, "forbidden", unauthorized, {
      ...command(),
      expected_version: docSuperRestore.version,
    });
  }

  const restoredByOwner = await ok(
    `/knowledge/${docTarget.id}/enable`,
    { ...command(), expected_version: docTarget.version },
    "bob",
  );
  assert.equal(restoredByOwner.state, "enabled");

  for (const role of ["dave", "carol"]) {
    const head = await ok(`/knowledge/${docTarget.id}`, undefined, role);
    assert.equal(head.entries.find((e) => e.entry_id === "body").effective_value, targetV2);
    const hist = await ok(`/knowledge/${docTarget.id}?version=1`, undefined, role);
    assert.equal(hist.entries.find((e) => e.entry_id === "body").effective_value, targetV1);
    const full = await ok(`/knowledge/${docTarget.id}/document`, undefined, role);
    assert.equal(full.body, targetV2);
    const children = await ok(`/knowledge?related_id=${encodeURIComponent(docTarget.id)}`, undefined, role);
    assert.deepEqual(children.objects.map((o) => o.id), [childTerm.id]);
    const listed = await ok(`/knowledge?directory=all&q=${queryParam}`, undefined, role);
    assert.ok(listed.objects.some((o) => o.id === docTarget.id));
  }
  const daveCorrAfterRestore = await ok("/semantic-corrections", undefined, "dave");
  assert.ok(daveCorrAfterRestore.corrections.some((c) => c.id === corrDocDave.id && c.original_value === targetV2));
  assert.equal((await ok(`/semantic-corrections/${corrDocDave.id}`, undefined, "dave")).original_value, targetV2);
  assert.equal((await ok(`/semantic-corrections/${corrDocCarol.id}`, undefined, "carol")).original_value, targetV2);

  // 超管恢复 bob 负责的另一份停用文档。
  await expectError(`/knowledge/${docSuperRestore.id}`, 404, "not_available", "dave");
  const restoredBySuper = await ok(
    `/knowledge/${docSuperRestore.id}/enable`,
    { ...command(), expected_version: docSuperRestore.version },
    "alice",
  );
  assert.equal(restoredBySuper.state, "enabled");
  for (const role of ["dave", "carol"]) {
    const restored = await ok(`/knowledge/${docSuperRestore.id}`, undefined, role);
    assert.equal(restored.entries.find((e) => e.entry_id === "body").effective_value, superRestoreSecret);
    assert.equal((await ok(`/knowledge/${docSuperRestore.id}/document`, undefined, role)).body, superRestoreSecret);
  }
  checks.push("非超管负责人与超级维护者分别恢复停用文档后，普通成员与他对象维护者重新可读正文、历史与纠错");

  const modelLedger = h.sql(
    "SELECT JSON_OBJECT('agent_runs',(SELECT COUNT(*) FROM agent_runs),'model_call_attempts',(SELECT COUNT(*) FROM model_call_attempts),'maintenance_model_calls',(SELECT COUNT(*) FROM maintenance_model_calls),'trial_allocated_calls',(SELECT COALESCE(SUM(allocated_calls),0) FROM model_trials))",
  )[0];
  const zeroModelProof = {
    captured_runs: h.captured.length,
    ...modelLedger,
    runtime_config: {
      pi_offline: h.env.PI_OFFLINE,
      start_worker: false,
      provider_key_present: Boolean(h.env.DEEPSEEK_API_KEY),
    },
  };
  assert.equal(zeroModelProof.captured_runs, 0);
  assert.equal(zeroModelProof.agent_runs, 0);
  assert.equal(zeroModelProof.model_call_attempts, 0);
  assert.equal(zeroModelProof.maintenance_model_calls, 0);
  assert.equal(zeroModelProof.trial_allocated_calls, 0);

  const summary = {
    passed: checks.length,
    checks,
    zero_model_proof: zeroModelProof,
    evidence: "isolated MySQL ledger and local capture verified zero model calls; 4 authenticated dev roles",
  };
  await mkdir(".local/checks", { recursive: true });
  await writeFile(
    ".local/checks/disabled-document-access.json",
    JSON.stringify(summary, null, 2),
  );
  console.log(JSON.stringify(summary));
} finally {
  await h.close();
}
