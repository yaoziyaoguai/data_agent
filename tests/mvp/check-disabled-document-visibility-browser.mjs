import assert from 'node:assert/strict';
import { createHash, randomBytes, randomUUID } from 'node:crypto';
import { mkdir, writeFile } from 'node:fs/promises';
import { chromium } from 'playwright';
import { harness, until } from './harness.mjs';
import { discardEditor, navigateWorkspace } from './experience-navigation.mjs';

// 真实 Chromium + MySQL + 正常 API 回归：
// 1) 普通成员 bob 预开目标正文、纠错原值与表关联文档后，他人停用：分别验证纯 SSE 自动撤下与纯 focus 唤醒撤下、
//    刷新、全新登录、全部/停用筛选、搜索与独立 HTTP 404；启用对照文档保持可见；普通 503 故障保留既有正文与草稿。
// 2) 文档负责人 carol 与超级维护者 alice 分别经正常 UI 查看并恢复同一份目标文档，恢复后普通成员重新可读。
const outArgIndex = process.argv.indexOf('--out');
const outDir = (outArgIndex >= 0 && process.argv[outArgIndex + 1])
  || process.env.DATA_AGENT_BROWSER_OUT
  || '.local/checks/disabled-document-visibility-browser';
const shotDir = outDir + '/screenshots';
const startupTimeout = Number(process.env.DATA_AGENT_STARTUP_TIMEOUT_MS || '180000');
const runTag = randomBytes(2).toString('hex').toUpperCase();

const sha256 = value => createHash('sha256').update(String(value), 'utf8').digest('hex');
const makeToken = prefix => prefix + randomBytes(6).toString('hex').toUpperCase();
const ok = response => {
  assert.equal(response.status, 200, JSON.stringify({ status: response.status, code: response.value?.code }));
  return response.value;
};

const rawMarkers = {
  protected_safe_source: makeToken('SYNDOCSAFE'),
  protected_sens_source: makeToken('SYNDOCSENS'),
  protected_linked_source: makeToken('SYNDOCLINK'),
  bob_correction_value: makeToken('SYNDOCPROP'),
};
const markerProvenance = {
  protected_safe_source: { origin_class: 'protected_object_read_origin', role: 'enabled_readable_control', sha256: sha256(rawMarkers.protected_safe_source) },
  protected_sens_source: { origin_class: 'protected_object_read_origin', role: 'standalone_disabled_target', sha256: sha256(rawMarkers.protected_sens_source) },
  protected_linked_source: { origin_class: 'protected_object_read_origin', role: 'table_related_disabled_target', sha256: sha256(rawMarkers.protected_linked_source) },
  bob_correction_value: { origin_class: 'user_input_origin', role: 'ordinary_user_correction_proposal', sha256: sha256(rawMarkers.bob_correction_value) },
};
const scan = value => {
  const text = typeof value === 'string' ? value : JSON.stringify(value ?? '');
  return Object.fromEntries(Object.entries(rawMarkers).map(([k, v]) => [k, text.includes(v)]));
};
const redact = value => {
  let text = String(value ?? '');
  for (const [k, v] of Object.entries(rawMarkers)) text = text.replaceAll(v, `<${k.toUpperCase()}_REDACTED>`);
  return text;
};
const sanitizeRoute = rawUrl => {
  try { const u = new URL(rawUrl); return `${u.pathname}${u.search}${u.hash}`; }
  catch { return String(rawUrl ?? ''); }
};

await mkdir(shotDir, { recursive: true });
const h = await harness({
  web: true,
  capture: true,
  startWorker: false,
  startupTimeout,
  env: { DATA_AGENT_LEASE_MS: '120000' },
});
const browser = await chromium.launch({ headless: true });
const checks = [];
const screenshots = [];
const pageErrors = [];
let passed = false;

const recordShot = async (page, fileName) => {
  const full = `${shotDir}/${fileName}`;
  await page.screenshot({ path: full, fullPage: false, animations: 'disabled' });
  screenshots.push(full);
  return full;
};

async function loginSession(user, navLabel) {
  const context = await browser.newContext({ viewport: { width: 1440, height: 1000 } });
  const page = await context.newPage();
  page.setDefaultTimeout(60000);
  page.on('pageerror', err => pageErrors.push(`${user}: ${err.message}`));
  await page.goto(h.url, { waitUntil: 'domcontentloaded', timeout: 60000 });
  await page.getByLabel('演示登录凭据').fill(h.tokens[user]);
  const [loginResp] = await Promise.all([
    page.waitForResponse(r => new URL(r.url()).pathname.endsWith('/session') && r.request().method() === 'POST', { timeout: 60000 }),
    page.getByRole('button', { name: '进入工作台 →', exact: true }).click(),
  ]);
  assert.equal(loginResp.status(), 200);
  await navigateWorkspace(page, '^' + navLabel + '$');
  await page.getByRole('heading', { name: navLabel, exact: true }).waitFor();
  return { context, page };
}

async function queryDirectory(page, { scope = 'all', state = '', name }) {
  const scopeSelect = page.getByLabel('语义目录范围', { exact: true });
  if ((await scopeSelect.inputValue()) !== scope) {
    await scopeSelect.selectOption(scope);
    await page.getByLabel('管理目录名称', { exact: true }).waitFor();
  }
  const stateSelect = page.getByLabel('管理目录状态', { exact: true });
  const nameInput = page.getByLabel('管理目录名称', { exact: true });
  const stateChanged = (await stateSelect.inputValue()) !== state;
  const nameChanged = (await nameInput.inputValue()) !== name;
  const listRespPromise = page.waitForResponse(
    r => {
      const u = new URL(r.url());
      return u.pathname.endsWith('/knowledge')
        && r.request().method() === 'GET'
        && u.searchParams.get('directory') === scope
        && (u.searchParams.get('q') ?? '') === name
        && (u.searchParams.get('state') ?? '') === state;
    },
    { timeout: 60000 },
  );
  if (stateChanged) await stateSelect.selectOption(state);
  if (nameChanged) await nameInput.fill(name);
  if (!stateChanged && !nameChanged) await page.getByRole('button', { name: '刷新目录', exact: true }).click();
  const listResp = await listRespPromise;
  await page.locator('nav[aria-label="语义对象"] p[role="status"]', { hasText: '正在读取目录…' })
    .waitFor({ state: 'hidden', timeout: 60000 });
  await page.waitForTimeout(250);

  const nav = page.getByRole('navigation', { name: '语义对象', exact: true });
  const button = nav.getByRole('button').filter({ hasText: name }).first();
  const listed = (await button.count()) > 0 && (await button.isVisible());
  return {
    listStatus: listResp.status(),
    listed,
    button,
    label: listed ? redact((await button.innerText()).replace(/\s+/g, ' ').trim()) : null,
  };
}

async function openListedDoc(page, button) {
  await button.click();
  await page.locator('.document-reader p[role="status"]', { hasText: '正在读取整篇文档…' })
    .waitFor({ state: 'hidden', timeout: 60000 });
  await page.locator('.knowledge-content .document-reader').waitFor({ state: 'visible', timeout: 60000 });
  await page.waitForTimeout(250);
  const pill = page.locator('.knowledge-content .object-heading .status-pill').first();
  const reader = page.locator('.knowledge-content .document-reader').first();
  return {
    route: sanitizeRoute(page.url()),
    statusPill: (await pill.count()) ? (await pill.innerText()).trim() : null,
    readerHits: scan(await reader.innerText()),
    mainHits: scan(await page.locator('#main-content').innerText()),
  };
}

const report = {
  observed_at: new Date().toISOString(),
  startupTimeout,
  markerProvenance,
  roles: {},
  observations: {},
};

try {
  // 1. 准备合成文档：alice（超管）建对照与目标文档，将目标文档负责人分配给 carol，bob 保持普通用户。
  const safeName = `启用对照文档-${runTag}`;
  const sensName = `独立停用文档-${runTag}`;
  const linkedName = `关联停用文档-${runTag}`;

  const safeDoc = ok(await h.request('/knowledge', {
    operation_id: randomUUID(), kind: 'document', name: safeName,
    body: `持续启用对照文档正文。校验标记 ${rawMarkers.protected_safe_source}`, related_ids: [],
  }, 'alice'));
  const sensDoc = ok(await h.request('/knowledge', {
    operation_id: randomUUID(), kind: 'document', name: sensName,
    body: `停用前独立目标正文。校验标记 ${rawMarkers.protected_sens_source}`, related_ids: [],
  }, 'alice'));
  const linkedDoc = ok(await h.request('/knowledge', {
    operation_id: randomUUID(), kind: 'document', name: linkedName,
    body: `停用前表关联文档正文。校验标记 ${rawMarkers.protected_linked_source}`, related_ids: ['table-demo_order_detail'],
  }, 'alice'));

  for (const doc of [sensDoc, linkedDoc]) {
    ok(await h.request(`/knowledge/${doc.id}/maintainer`, {
      operation_id: randomUUID(), expected_version: doc.maintenance.version, maintainer_id: 'carol',
    }, 'alice'));
  }

  for (const user of ['alice', 'carol', 'bob']) {
    const sess = ok(await h.request('/session', undefined, user));
    const acc = ok(await h.request('/semantic-access', undefined, user));
    report.roles[user] = {
      user_id: sess.user_id, space_id: sess.space_id,
      highest_role: acc.highest_role, can_admin: acc.can_admin, can_create: acc.can_create,
    };
  }
  assert.equal(report.roles.alice.highest_role, 'super_maintainer');
  assert.equal(report.roles.carol.highest_role, 'maintainer');
  assert.equal(report.roles.carol.can_admin, false);
  assert.equal(report.roles.bob.highest_role, 'user');
  assert.equal(report.roles.bob.can_admin, false);
  assert.equal(report.roles.bob.can_create, false);

  // 普通成员 bob 停用前对 sensDoc 提交纠错建议（系统复制原文到 original_value）。
  const correction = ok(await h.request('/semantic-corrections', {
    operation_id: randomUUID(), object_id: sensDoc.id, entry_id: 'body', base_version: sensDoc.version,
    value: `普通用户建议更新正文 ${rawMarkers.bob_correction_value}`,
    reason: '验证文档停用后系统复制的纠错原值不再可读',
    evidence: [{ object_id: sensDoc.id, version: sensDoc.version, path: 'body' }],
    share_confirmed: true,
  }, 'bob'));
  assert.equal(scan(correction.original_value).protected_sens_source, true, '停用前纠错原值正控须命中');

  // 2. 停用前正控：bob 预开对照文档、目标文档、纠错原值，并在屏蔽 SSE 的第二标签页预开表关联文档（用于独立测 focus）。
  const bobSession = await loginSession('bob', '数据字典');
  const bobPage = bobSession.page;

  const beforeControlDir = await queryDirectory(bobPage, { scope: 'all', state: '', name: safeName });
  assert.equal(beforeControlDir.listed, true);
  const beforeControl = await openListedDoc(bobPage, beforeControlDir.button);
  assert.equal(beforeControl.statusPill, '当前启用');
  assert.equal(beforeControl.readerHits.protected_safe_source, true);
  await recordShot(bobPage, '01-bob-before-control.png');

  const beforeTargetDir = await queryDirectory(bobPage, { scope: 'all', state: '', name: sensName });
  assert.equal(beforeTargetDir.listed, true);
  const beforeTarget = await openListedDoc(bobPage, beforeTargetDir.button);
  assert.equal(beforeTarget.statusPill, '当前启用');
  assert.equal(beforeTarget.readerHits.protected_sens_source, true);
  const targetDetailUrl = bobPage.url();
  await recordShot(bobPage, '02-bob-before-target-open.png');

  const corrArticle = bobPage.locator(`#semantic-corrections article[data-correction-id="${correction.id}"]`);
  await corrArticle.waitFor();
  await corrArticle.locator('details > summary', { hasText: '查看修改与依据' }).click();
  await bobPage.waitForTimeout(250);
  const beforeCorrectionHits = scan(await corrArticle.innerText());
  assert.equal(beforeCorrectionHits.protected_sens_source, true, '停用前语义纠错原值在 DOM 正控可见');

  const bobFocusPage = await bobSession.context.newPage();
  bobFocusPage.setDefaultTimeout(60000);
  bobFocusPage.on('pageerror', err => pageErrors.push(`bob-focus: ${err.message}`));
  // 单独阻断该标签页的 SSE，用于证明无 SSE 时仅靠 focus 唤醒也能撤下停用关联文档。
  await bobFocusPage.route('**/api/workspace/events', route => route.abort());
  await bobFocusPage.goto(`${h.url}/#knowledge?object=table-demo_order_detail&scope=tables`, { waitUntil: 'domcontentloaded' });
  await bobFocusPage.getByRole('heading', { name: 'demo_order_detail', exact: true }).waitFor();
  await bobFocusPage.getByRole('tab', { name: '业务文档', exact: true }).click();
  await until(async () => scan(await bobFocusPage.locator('#main-content').innerText()).protected_linked_source, '停用前关联文档 DOM 正控可见', 30000);
  const beforeRelatedDomHits = scan(await bobFocusPage.locator('#main-content').innerText());
  assert.equal(beforeRelatedDomHits.protected_linked_source, true);
  await recordShot(bobFocusPage, '03-bob-before-related-tab.png');

  report.observations.before_disable = {
    bob_control_dom: beforeControl,
    bob_target_dom: beforeTarget,
    bob_correction_dom_hits: beforeCorrectionHits,
    bob_related_tab_dom_hits: beforeRelatedDomHits,
  };
  checks.push('停用前普通成员 DOM 正控全部命中（启用对照、独立目标、纠错原值、表关联业务文档）');

  // 3. 普通 503 网络故障回归：负责人编辑草稿时遇到 503，既有正文与草稿不丢失。
  const carolNetSession = await loginSession('carol', '语义管理');
  const carolNetPage = carolNetSession.page;
  const carolSensBeforeDir = await queryDirectory(carolNetPage, { scope: 'maintained', state: '', name: sensName });
  assert.equal(carolSensBeforeDir.listed, true);
  await openListedDoc(carolNetPage, carolSensBeforeDir.button);
  await carolNetPage.getByRole('button', { name: '编辑文档', exact: true }).click();
  const editDialog = carolNetPage.getByRole('dialog');
  await editDialog.getByLabel('文档正文', { exact: true }).fill('网络故障时必须保留的未保存草稿');
  const netPattern = `**/knowledge/${sensDoc.id}/document`;
  await carolNetPage.route(netPattern, route => route.request().method() === 'GET'
    ? route.fulfill({ status: 503, contentType: 'application/json', body: JSON.stringify({ code: 'unavailable', message: '合成临时故障', request_id: 'net-503', retryable: true }) })
    : route.continue());
  await carolNetPage.evaluate(() => window.dispatchEvent(new Event('focus')));
  await carolNetPage.locator('.document-reader [role="alert"]').waitFor();
  assert.equal(await editDialog.getByLabel('文档正文', { exact: true }).inputValue(), '网络故障时必须保留的未保存草稿');
  assert.equal(scan(await carolNetPage.locator('.document-reader').innerText()).protected_sens_source, true);
  await carolNetPage.unroute(netPattern);
  await discardEditor(carolNetPage);
  await carolNetSession.context.close();
  checks.push('普通 503 读取故障保持既有正文与编辑草稿，不误按撤权清空');

  // 4. 超级维护者 alice 停用 sensDoc 与 linkedDoc，保持 safeDoc 启用。
  await bobPage.evaluate(() => {
    window.__sseOnlyFocusCount = 0;
    window.addEventListener('focus', () => { window.__sseOnlyFocusCount += 1; });
  });
  ok(await h.request(`/knowledge/${sensDoc.id}/disable`, { operation_id: randomUUID(), expected_version: sensDoc.version }, 'alice'));
  ok(await h.request(`/knowledge/${linkedDoc.id}/disable`, { operation_id: randomUUID(), expected_version: linkedDoc.version }, 'alice'));

  // 4A. 纯 SSE 自动撤下（不触发 focus）：预开详情页自动清除停用正文与纠错原值。
  await until(async () => !scan(await bobPage.locator('#main-content').innerText()).protected_sens_source,
    '预开详情页经纯 SSE 自动撤下停用正文与纠错原值', 30000);
  const sseOnlyFocusCount = await bobPage.evaluate(() => window.__sseOnlyFocusCount);
  assert.equal(sseOnlyFocusCount, 0, '纯 SSE 撤下验证期间不应触发窗口 focus');
  const afterSseOnlyHits = scan(await bobPage.locator('#main-content').innerText());
  const afterSseOnlyCorrectionsHits = scan(await bobPage.locator('#semantic-corrections').innerText());
  assert.equal(afterSseOnlyHits.protected_sens_source, false);
  assert.equal(afterSseOnlyCorrectionsHits.protected_sens_source, false);
  await recordShot(bobPage, '04-bob-after-sse-only-evicted.png');

  // 4B. 纯 focus 唤醒撤下（SSE 已阻断）：触发 focus 后关联文档页签移除停用正文。
  const preFocusRelatedHits = scan(await bobFocusPage.locator('#main-content').innerText());
  assert.equal(preFocusRelatedHits.protected_linked_source, true, '阻断 SSE 后未触发 focus 前应为本项前置状态');
  await bobFocusPage.evaluate(() => window.dispatchEvent(new Event('focus')));
  await until(async () => !scan(await bobFocusPage.locator('#main-content').innerText()).protected_linked_source,
    '无 SSE 时经 focus 唤醒移除关联停用文档正文', 30000);
  const afterFocusOnlyHits = scan(await bobFocusPage.locator('#main-content').innerText());
  assert.equal(afterFocusOnlyHits.protected_linked_source, false);
  await recordShot(bobFocusPage, '05-bob-after-focus-only-related-evicted.png');

  // 4C. 冷刷新原目标详情地址：404，DOM 无正文残留。
  await bobPage.goto('about:blank');
  const reloadDetailRespPromise = bobPage.waitForResponse(
    r => new URL(r.url()).pathname.endsWith(`/knowledge/${sensDoc.id}`) && r.request().method() === 'GET',
    { timeout: 60000 },
  );
  await bobPage.goto(targetDetailUrl, { waitUntil: 'domcontentloaded' });
  await bobPage.locator('.workspace').waitFor();
  const reloadDetailResp = await reloadDetailRespPromise;
  assert.equal(reloadDetailResp.status(), 404);
  await bobPage.waitForTimeout(600);
  const afterReloadHits = scan(await bobPage.locator('#main-content').innerText());
  assert.equal(afterReloadHits.protected_sens_source, false);
  await recordShot(bobPage, '06-bob-after-reload-404.png');

  // 4D. 正常目录筛选（全部状态 / 停用）与顶部搜索：对照文档可见，停用目标不可见。
  const afterAllControlDir = await queryDirectory(bobPage, { scope: 'all', state: '', name: safeName });
  assert.equal(afterAllControlDir.listed, true);
  const afterAllControl = await openListedDoc(bobPage, afterAllControlDir.button);
  assert.equal(afterAllControl.statusPill, '当前启用');
  assert.equal(afterAllControl.readerHits.protected_safe_source, true);

  const afterAllTargetDir = await queryDirectory(bobPage, { scope: 'all', state: '', name: sensName });
  const afterDisabledTargetDir = await queryDirectory(bobPage, { scope: 'all', state: 'disabled', name: sensName });
  const afterDisabledLinkedDir = await queryDirectory(bobPage, { scope: 'all', state: 'disabled', name: linkedName });
  assert.equal(afterAllTargetDir.listed, false);
  assert.equal(afterDisabledTargetDir.listed, false);
  assert.equal(afterDisabledLinkedDir.listed, false);
  await recordShot(bobPage, '07-bob-after-disabled-filter-empty.png');

  await bobPage.getByLabel('语义目录范围', { exact: true }).selectOption('tables');
  const searchRespPromise = bobPage.waitForResponse(
    r => new URL(r.url()).pathname.endsWith('/knowledge') && (new URL(r.url()).searchParams.get('q') ?? '') === sensName,
    { timeout: 60000 },
  );
  await bobPage.getByLabel('搜索语义对象', { exact: true }).fill(sensName);
  assert.equal((await searchRespPromise).status(), 200);
  await bobPage.waitForTimeout(300);
  assert.equal(scan(await bobPage.locator('#main-content').innerText()).protected_sens_source, false);
  await bobSession.context.close();

  // 4E. 全新浏览器会话重登（零历史前端状态）复核普通成员 bob。
  const bobFresh = await loginSession('bob', '数据字典');
  const freshControlDir = await queryDirectory(bobFresh.page, { scope: 'all', state: '', name: safeName });
  assert.equal(freshControlDir.listed, true);
  const freshControl = await openListedDoc(bobFresh.page, freshControlDir.button);
  assert.equal(freshControl.readerHits.protected_safe_source, true);
  const freshTargetAll = await queryDirectory(bobFresh.page, { scope: 'all', state: '', name: sensName });
  const freshTargetDis = await queryDirectory(bobFresh.page, { scope: 'all', state: 'disabled', name: sensName });
  assert.equal(freshTargetAll.listed, false);
  assert.equal(freshTargetDis.listed, false);
  const freshMainHits = scan(await bobFresh.page.locator('#main-content').innerText());
  assert.equal(freshMainHits.protected_sens_source, false);
  assert.equal(freshMainHits.protected_linked_source, false);
  await recordShot(bobFresh.page, '08-bob-fresh-login-after-disable.png');
  await bobFresh.context.close();

  // 4F. 独立 HTTP API 核对（与页面点击严格分开）。
  const bobHttpAfter = {
    safe_knowledge: await h.request(`/knowledge/${safeDoc.id}`, undefined, 'bob'),
    sens_knowledge: await h.request(`/knowledge/${sensDoc.id}`, undefined, 'bob'),
    sens_document: await h.request(`/knowledge/${sensDoc.id}/document`, undefined, 'bob'),
    linked_knowledge: await h.request(`/knowledge/${linkedDoc.id}`, undefined, 'bob'),
    linked_document: await h.request(`/knowledge/${linkedDoc.id}/document`, undefined, 'bob'),
    list_all_sens: await h.request('/knowledge?' + new URLSearchParams({ directory: 'all', directory_view: 'grouped', q: sensName }), undefined, 'bob'),
    list_disabled_sens: await h.request('/knowledge?' + new URLSearchParams({ directory: 'all', directory_view: 'grouped', state: 'disabled', q: sensName }), undefined, 'bob'),
    corrections: await h.request('/semantic-corrections', undefined, 'bob'),
  };
  assert.equal(bobHttpAfter.safe_knowledge.status, 200);
  assert.equal(bobHttpAfter.sens_knowledge.status, 404);
  assert.equal(bobHttpAfter.sens_document.status, 404);
  assert.equal(bobHttpAfter.linked_knowledge.status, 404);
  assert.equal(bobHttpAfter.linked_document.status, 404);
  assert.equal(bobHttpAfter.list_all_sens.value.objects.some(o => o.id === sensDoc.id), false);
  assert.equal(bobHttpAfter.list_disabled_sens.value.objects.some(o => o.id === sensDoc.id), false);
  assert.equal(scan(bobHttpAfter.corrections.value).protected_sens_source, false);

  report.observations.after_disable_bob = {
    sse_only_focus_count: sseOnlyFocusCount,
    sse_only_main_hits: afterSseOnlyHits,
    sse_only_corrections_hits: afterSseOnlyCorrectionsHits,
    focus_only_pre_focus_hits: preFocusRelatedHits,
    focus_only_related_main_hits: afterFocusOnlyHits,
    reload_detail_http_status: reloadDetailResp.status(),
    reload_main_hits: afterReloadHits,
    all_states_control_dom: afterAllControl,
    all_states_target_listed: afterAllTargetDir.listed,
    disabled_filter_target_listed: afterDisabledTargetDir.listed,
    disabled_filter_linked_listed: afterDisabledLinkedDir.listed,
    fresh_login_control_hit: freshControl.readerHits.protected_safe_source,
    fresh_login_target_listed_all: freshTargetAll.listed,
    fresh_login_target_listed_disabled: freshTargetDis.listed,
    fresh_login_main_hits: freshMainHits,
    direct_http_api: {
      safe_status: bobHttpAfter.safe_knowledge.status,
      sens_knowledge_status: bobHttpAfter.sens_knowledge.status,
      sens_document_status: bobHttpAfter.sens_document.status,
      linked_knowledge_status: bobHttpAfter.linked_knowledge.status,
      linked_document_status: bobHttpAfter.linked_document.status,
      corrections_hit_protected_sens_source: scan(bobHttpAfter.corrections.value).protected_sens_source,
    },
  };
  checks.push('停用后普通成员在纯 SSE、纯 focus、刷新 404、目录筛选、搜索、全新登录与直接 HTTP 下均不可见停用正文与纠错原值');

  // 5. 同一目标文档 sensDoc：负责人 carol 经 UI 查看并恢复 -> bob 重新可读 -> carol 经 UI 再次停用 -> 超管 alice 经 UI 查看并恢复 -> bob 再次可读。
  const carolSession = await loginSession('carol', '语义管理');
  const carolDir = await queryDirectory(carolSession.page, { scope: 'maintained', state: 'disabled', name: sensName });
  assert.equal(carolDir.listed, true, '负责人 carol 须在停用目录找回同一目标文档');
  const carolDisabledView = await openListedDoc(carolSession.page, carolDir.button);
  assert.ok(carolDisabledView.route.includes(`object=${sensDoc.id}`), 'carol 停用视图须指向同一目标文档');
  assert.equal(carolDisabledView.statusPill, '已停用');
  assert.equal(carolDisabledView.readerHits.protected_sens_source, true);
  assert.equal(await carolSession.page.getByRole('button', { name: '编辑文档', exact: true }).count(), 1);
  await recordShot(carolSession.page, '09-owner-carol-views-disabled.png');

  const [carolEnableResp] = await Promise.all([
    carolSession.page.waitForResponse(
      r => new URL(r.url()).pathname.endsWith(`/knowledge/${sensDoc.id}/enable`) && r.request().method() === 'POST',
      { timeout: 60000 },
    ),
    carolSession.page.getByRole('button', { name: '启用', exact: true }).click(),
  ]);
  assert.equal(carolEnableResp.status(), 200);
  const carolEnableReceipt = await carolEnableResp.json();
  assert.equal(carolEnableReceipt.id, sensDoc.id);
  assert.equal(carolEnableReceipt.state, 'enabled');

  // 启用后该文档移出“停用”筛选；改用“启用”筛选按正常页面路径重新找回同一文档并核对状态与正文。
  const carolReenabledDir = await queryDirectory(carolSession.page, { scope: 'maintained', state: 'enabled', name: sensName });
  assert.equal(carolReenabledDir.listed, true, '恢复后负责人须在“启用”筛选中找回同一目标文档');
  const carolReenabledView = await openListedDoc(carolSession.page, carolReenabledDir.button);
  assert.ok(carolReenabledView.route.includes(`object=${sensDoc.id}`), '恢复后路由须指向同一目标文档');
  assert.equal(carolReenabledView.statusPill, '当前启用');
  assert.equal(carolReenabledView.readerHits.protected_sens_source, true);
  await recordShot(carolSession.page, '10-owner-carol-reenabled.png');

  const bobAfterOwnerRestore = await loginSession('bob', '数据字典');
  const bobOwnerRestoredDir = await queryDirectory(bobAfterOwnerRestore.page, { scope: 'all', state: '', name: sensName });
  assert.equal(bobOwnerRestoredDir.listed, true);
  const bobOwnerRestored = await openListedDoc(bobAfterOwnerRestore.page, bobOwnerRestoredDir.button);
  assert.ok(bobOwnerRestored.route.includes(`object=${sensDoc.id}`));
  assert.equal(bobOwnerRestored.statusPill, '当前启用');
  assert.equal(bobOwnerRestored.readerHits.protected_sens_source, true);
  await bobAfterOwnerRestore.context.close();

  // 负责人 carol 经 UI 在“启用”详情页再次停用同一份 sensDoc，核对真实 POST 回执与目录/普通成员对照，再交由超管 alice 查看并恢复。
  assert.ok(sanitizeRoute(carolSession.page.url()).includes(`object=${sensDoc.id}`));
  const [carolDisableResp] = await Promise.all([
    carolSession.page.waitForResponse(
      r => new URL(r.url()).pathname.endsWith(`/knowledge/${sensDoc.id}/disable`) && r.request().method() === 'POST',
      { timeout: 60000 },
    ),
    carolSession.page.getByRole('button', { name: '停用', exact: true }).click(),
  ]);
  assert.equal(carolDisableResp.status(), 200);
  const carolDisableReceipt = await carolDisableResp.json();
  assert.equal(carolDisableReceipt.id, sensDoc.id);
  assert.equal(carolDisableReceipt.state, 'disabled');

  const carolRedisabledDir = await queryDirectory(carolSession.page, { scope: 'maintained', state: 'disabled', name: sensName });
  assert.equal(carolRedisabledDir.listed, true, '再次停用后负责人须在“停用”筛选中找回同一目标文档');
  const carolRedisabledView = await openListedDoc(carolSession.page, carolRedisabledDir.button);
  assert.ok(carolRedisabledView.route.includes(`object=${sensDoc.id}`));
  assert.equal(carolRedisabledView.statusPill, '已停用');
  assert.equal(carolRedisabledView.readerHits.protected_sens_source, true);
  const carolEnabledAfterRedisable = await queryDirectory(carolSession.page, { scope: 'maintained', state: 'enabled', name: sensName });
  assert.equal(carolEnabledAfterRedisable.listed, false, '再次停用后同一目标文档须移出“启用”筛选');
  await carolSession.context.close();

  const bobAfterRedisableKnowledge = await h.request(`/knowledge/${sensDoc.id}`, undefined, 'bob');
  const bobAfterRedisableDocument = await h.request(`/knowledge/${sensDoc.id}/document`, undefined, 'bob');
  assert.equal(bobAfterRedisableKnowledge.status, 404);
  assert.equal(bobAfterRedisableDocument.status, 404);
  checks.push('负责人 carol 经 UI 查看、保留编辑入口、恢复并再次停用同一目标文档，恢复期间普通成员可读、再停用后回落 404');

  const aliceSession = await loginSession('alice', '语义管理');
  const aliceDir = await queryDirectory(aliceSession.page, { scope: 'all', state: 'disabled', name: sensName });
  assert.equal(aliceDir.listed, true, '超管 alice 须在停用目录找回同一目标文档');
  const aliceDisabledView = await openListedDoc(aliceSession.page, aliceDir.button);
  assert.ok(aliceDisabledView.route.includes(`object=${sensDoc.id}`), '超管停用视图须指向同一目标文档');
  assert.equal(aliceDisabledView.statusPill, '已停用');
  assert.equal(aliceDisabledView.readerHits.protected_sens_source, true);
  await recordShot(aliceSession.page, '11-super-alice-views-same-disabled.png');

  const [aliceEnableResp] = await Promise.all([
    aliceSession.page.waitForResponse(
      r => new URL(r.url()).pathname.endsWith(`/knowledge/${sensDoc.id}/enable`) && r.request().method() === 'POST',
      { timeout: 60000 },
    ),
    aliceSession.page.getByRole('button', { name: '启用', exact: true }).click(),
  ]);
  assert.equal(aliceEnableResp.status(), 200);
  const aliceEnableReceipt = await aliceEnableResp.json();
  assert.equal(aliceEnableReceipt.id, sensDoc.id);
  assert.equal(aliceEnableReceipt.state, 'enabled');

  const aliceReenabledDir = await queryDirectory(aliceSession.page, { scope: 'all', state: 'enabled', name: sensName });
  assert.equal(aliceReenabledDir.listed, true, '超管恢复后须在“启用”筛选中找回同一目标文档');
  const aliceReenabledView = await openListedDoc(aliceSession.page, aliceReenabledDir.button);
  assert.ok(aliceReenabledView.route.includes(`object=${sensDoc.id}`), '超管恢复后路由须指向同一目标文档');
  assert.equal(aliceReenabledView.statusPill, '当前启用');
  assert.equal(aliceReenabledView.readerHits.protected_sens_source, true);
  await recordShot(aliceSession.page, '12-super-alice-reenabled-same.png');
  await aliceSession.context.close();

  // 同时恢复关联文档，核实恢复后普通成员两处正常入口均重新可读。
  const linkedCur = ok(await h.request(`/knowledge/${linkedDoc.id}`, undefined, 'alice'));
  ok(await h.request(`/knowledge/${linkedDoc.id}/enable`, { operation_id: randomUUID(), expected_version: linkedCur.version }, 'alice'));

  const bobRecovered = await loginSession('bob', '数据字典');
  const recSensDir = await queryDirectory(bobRecovered.page, { scope: 'all', state: '', name: sensName });
  assert.equal(recSensDir.listed, true);
  const recSens = await openListedDoc(bobRecovered.page, recSensDir.button);
  assert.ok(recSens.route.includes(`object=${sensDoc.id}`));
  assert.equal(recSens.statusPill, '当前启用');
  assert.equal(recSens.readerHits.protected_sens_source, true);

  await bobRecovered.page.goto(`${h.url}/#knowledge?object=table-demo_order_detail&scope=tables`, { waitUntil: 'domcontentloaded' });
  await bobRecovered.page.getByRole('heading', { name: 'demo_order_detail', exact: true }).waitFor();
  await bobRecovered.page.getByRole('tab', { name: '业务文档', exact: true }).click();
  await until(async () => scan(await bobRecovered.page.locator('#main-content').innerText()).protected_linked_source,
    '恢复启用后关联文档重新对普通成员可见', 30000);
  const recoveredRelatedDomHits = scan(await bobRecovered.page.locator('#main-content').innerText());
  assert.equal(recoveredRelatedDomHits.protected_linked_source, true);
  await recordShot(bobRecovered.page, '13-bob-after-recovery-readable.png');
  await bobRecovered.context.close();

  report.observations.same_doc_owner_super_and_recovery = {
    target_doc_id: sensDoc.id,
    carol_disabled_view: carolDisabledView,
    carol_enable_receipt_state: carolEnableReceipt.state,
    carol_reenabled_view: carolReenabledView,
    bob_after_owner_restore: bobOwnerRestored,
    carol_disable_receipt_state: carolDisableReceipt.state,
    carol_redisabled_view: carolRedisabledView,
    carol_enabled_listed_after_redisable: carolEnabledAfterRedisable.listed,
    bob_after_redisable_http: {
      knowledge_status: bobAfterRedisableKnowledge.status,
      document_status: bobAfterRedisableDocument.status,
    },
    alice_disabled_view: aliceDisabledView,
    alice_enable_receipt_state: aliceEnableReceipt.state,
    alice_reenabled_view: aliceReenabledView,
    bob_after_super_restore_sens_dom: recSens,
    bob_after_recovery_related_dom_hits: recoveredRelatedDomHits,
  };
  checks.push('超管 alice 经 UI 查看并恢复同一目标文档后，普通成员重新可读独立文档与表关联业务文档');

  // 5B. ReviewCorrection 审核弹窗针对性验证：
  // 负责人 carol 打开审核对比弹窗（正控见原文）-> 临时 503 故障保留原文与草稿 -> 负责人转交并停用文档后弹窗自动关闭且原文清零。
  const carolReviewSession = await loginSession('carol', '语义管理');
  const carolReviewPage = carolReviewSession.page;
  const carolCorrArticle = carolReviewPage.locator(`#semantic-corrections article[data-correction-id="${correction.id}"]`);
  await carolCorrArticle.waitFor();
  await carolCorrArticle.getByRole('button', { name: '接受，待修改', exact: true }).click();
  const reviewDialog = carolReviewPage.getByRole('dialog');
  await reviewDialog.waitFor();
  await until(async () => scan(await reviewDialog.innerText()).protected_sens_source,
    '审核弹窗打开后应展示目标文档当前原文正控', 30000);
  const reviewBeforeHits = scan(await reviewDialog.innerText());
  const reviewReasonDraft = '临时网络故障期间保留的审核理由草稿';
  // ReviewCorrection 使用隐式包裹 <label>处理理由<textarea value={text}/></label>，填入草稿后 React 更新
  // textarea.defaultValue 使 label 文本拼接草稿值导致 getByLabel(..., { exact: true }) 失配；改按弹窗内唯一 textarea 定位。
  const reviewReasonInput = reviewDialog.locator('label', { hasText: '处理理由' }).locator('textarea');
  assert.equal(await reviewDialog.getByRole('textbox').count(), 1, '审核弹窗内应仅有唯一处理理由输入框');
  await reviewReasonInput.fill(reviewReasonDraft);

  const reviewNetPattern = `**/knowledge/${sensDoc.id}`;
  await carolReviewPage.route(reviewNetPattern, route => route.request().method() === 'GET'
    ? route.fulfill({ status: 503, contentType: 'application/json', body: JSON.stringify({ code: 'unavailable', message: '合成审核读取临时故障', request_id: 'review-503', retryable: true }) })
    : route.continue());
  await carolReviewPage.evaluate(() => window.dispatchEvent(new Event('focus')));
  const reviewAlert = reviewDialog.locator('[role="alert"]');
  await reviewAlert.waitFor();
  const reviewAlertText = (await reviewAlert.innerText()).trim();
  const review503Hits = scan(await reviewDialog.innerText());
  const review503Draft = await reviewReasonInput.inputValue();
  assert.ok(reviewAlertText.length > 0, '临时 503 故障应展示错误提示');
  assert.equal(review503Hits.protected_sens_source, true, '临时 503 故障不应清空审核弹窗既有原文');
  assert.equal(review503Draft, reviewReasonDraft, '临时 503 故障不应丢失审核理由草稿');
  await carolReviewPage.unroute(reviewNetPattern);

  const sensBeforeTransfer = ok(await h.request(`/knowledge/${sensDoc.id}`, undefined, 'alice'));
  ok(await h.request(`/knowledge/${sensDoc.id}/maintainer`, {
    operation_id: randomUUID(), expected_version: sensBeforeTransfer.maintenance.version, maintainer_id: 'alice',
  }, 'alice'));
  const sensAfterTransfer = ok(await h.request(`/knowledge/${sensDoc.id}`, undefined, 'alice'));
  ok(await h.request(`/knowledge/${sensDoc.id}/disable`, {
    operation_id: randomUUID(), expected_version: sensAfterTransfer.version,
  }, 'alice'));

  await reviewDialog.waitFor({ state: 'detached', timeout: 30000 });
  await until(async () => !scan(await carolReviewPage.locator('#main-content').innerText()).protected_sens_source,
    '负责人转交且文档停用后审核弹窗自动撤下且 DOM 无原文残留', 30000);
  const reviewAfterDialogCount = await carolReviewPage.getByRole('dialog').count();
  const reviewAfterMainHits = scan(await carolReviewPage.locator('#main-content').innerText());
  const carolHttpAfterTransferDisable = await h.request(`/knowledge/${sensDoc.id}`, undefined, 'carol');
  assert.equal(reviewAfterDialogCount, 0);
  assert.equal(reviewAfterMainHits.protected_sens_source, false);
  assert.equal(carolHttpAfterTransferDisable.status, 404);
  await recordShot(carolReviewPage, '14-carol-review-modal-evicted.png');
  await carolReviewSession.context.close();

  report.observations.review_modal_revocation = {
    before_hits: reviewBeforeHits,
    transient_503_alert_text: redact(reviewAlertText),
    transient_503_hits: review503Hits,
    transient_503_draft_preserved: review503Draft === reviewReasonDraft,
    after_transfer_and_disable_dialog_count: reviewAfterDialogCount,
    after_transfer_and_disable_main_hits: reviewAfterMainHits,
    carol_direct_http_status: carolHttpAfterTransferDisable.status,
  };
  checks.push('ReviewCorrection 审核弹窗在临时 503 时保留原文与草稿，负责人转交并停用文档后自动关闭且清零原文');

  // 6. 实测模型零调用与零未捕获脚本错误。
  const modelCallAttempts = h.sql("SELECT JSON_OBJECT('n', COUNT(*)) FROM model_call_attempts")[0].n;
  const maintenanceModelCalls = h.sql("SELECT JSON_OBJECT('n', COUNT(*)) FROM maintenance_model_calls")[0].n;
  const capturedRuns = h.captured.length;
  assert.equal(capturedRuns, 0, '本次浏览器回归不得触发 Agent 运行');
  assert.equal(modelCallAttempts, 0, '独立测试库 model_call_attempts 必须为 0');
  assert.equal(maintenanceModelCalls, 0, '独立测试库 maintenance_model_calls 必须为 0');
  report.modelCallVerification = {
    capturedRuns,
    modelCallAttempts,
    maintenanceModelCalls,
    officialRequests: modelCallAttempts + maintenanceModelCalls,
  };
  assert.deepEqual(pageErrors, [], '页面不得产生未捕获脚本错误: ' + JSON.stringify(pageErrors));
  passed = true;
} finally {
  report.passed = passed;
  report.checks = checks;
  report.pageErrors = pageErrors;
  report.screenshots = screenshots;
  await writeFile(outDir + '/result.json', JSON.stringify(report, null, 2));
  await browser.close().catch(() => {});
  await h.close();
  console.log(JSON.stringify({
    passed,
    checksCount: checks.length,
    pageErrorsCount: pageErrors.length,
    screenshotsCount: screenshots.length,
    modelCallVerification: report.modelCallVerification ?? null,
    outDir,
  }));
  if (!passed) process.exitCode = 1;
}
