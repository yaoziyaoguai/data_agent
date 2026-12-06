import { BlockList, isIP } from 'node:net';
import { createDeliveryServer, loadTransportDeps } from './transport/server.ts';

const started = performance.now();
console.log('startup service=bridge stage=imports_started');

// 严格先校验全部运行配置与允许上游网段，非法配置在绑定端口前立即非零退出。
const token = process.env.DATA_AGENT_INTERNAL_TOKEN;
const apiUrl = process.env.DATA_AGENT_API_URL;
const port = Number(process.env.DATA_AGENT_BRIDGE_PORT);
if (!token || token.length < 32 || !apiUrl || !port || process.env.DATA_AGENT_MODE !== 'development') {
  throw new Error('explicit development configuration required');
}

const url = new URL(apiUrl);
const apiHost = url.hostname.replace(/^\[(.+)\]$/, '$1');
const policy = (process.env.DATA_AGENT_HTTP_UPSTREAMS ?? 'localhost,127.0.0.0/8,::1').split(',');
const subnets = new BlockList();
const hosts = [];
for (const segment of policy) {
  const entry = segment.trim();
  if (!entry) continue;
  if (!entry.includes('/')) {
    hosts.push(entry.replace(/^\[(.+)\]$/, '$1').toLowerCase());
    continue;
  }
  const [network, prefix, extra] = entry.split('/');
  const version = isIP(network);
  if (!version || !/^\d+$/.test(prefix) || extra !== undefined) throw new Error('invalid API upstream subnet');
  subnets.addSubnet(network, Number(prefix), version === 4 ? 'ipv4' : 'ipv6');
}
const apiVersion = isIP(apiHost);
const allowed = hosts.includes(apiHost) ||
  (apiVersion !== 0 && subnets.check(apiHost, apiVersion === 4 ? 'ipv4' : 'ipv6'));
if (url.protocol !== 'http:' || url.username || url.password || !allowed) {
  throw new Error('permitted API upstream required');
}

let preloadFailed = false;
let shuttingDown = false;
let shutdownHandlersInstalled = false;
let deliverReady: Promise<typeof import('./session/deliver.ts').deliver> | undefined;
let preloadTimer: ReturnType<typeof setTimeout> | undefined;

const yieldEventLoop = () => new Promise<void>((resolve) => setImmediate(resolve));

const shutdown = () => {
  if (shuttingDown) return;
  shuttingDown = true;
  if (preloadTimer) {
    clearTimeout(preloadTimer);
    preloadTimer = undefined;
  }
  server.once('close', () => {
    if (!preloadFailed) process.exit(0);
  });
  server.drain();
};

// 用 process.on 保持监听器常驻，避免 pi-coding-agent 引入的 signal-exit 在排空期间误判无其他监听器而直接强杀进程。
const installShutdownHandlers = () => {
  if (shutdownHandlersInstalled) return;
  shutdownHandlersInstalled = true;
  process.on('SIGINT', shutdown);
  process.on('SIGTERM', shutdown);
};

const startPreload = () => {
  if (preloadTimer) {
    clearTimeout(preloadTimer);
    preloadTimer = undefined;
  }
  if (deliverReady) return deliverReady;
  // 监听与首个 /health 后分段预热契约校验器与 Pi SDK，段间让出事件循环；导入失败立即标记不健康并优雅停机非零退出。
  deliverReady = (async () => {
    await loadTransportDeps();
    await yieldEventLoop();
    await import('@earendil-works/pi-ai');
    await yieldEventLoop();
    const { deliver } = await import('./session/deliver.ts');
    installShutdownHandlers();
    console.log('startup service=bridge stage=imports_ready elapsed_ms=' + Math.round(performance.now() - started));
    const rawProfile = process.env.DATA_AGENT_MODEL_PROFILE;
    if (!shuttingDown && rawProfile) {
      void import('./provider/controlled.ts')
        .then(({ warmProviderStream }) => (shuttingDown ? undefined : warmProviderStream(rawProfile)))
        .catch((error) => {
          console.error('bridge_provider_warmup_failed', error);
        });
    }
    return deliver;
  })();
  deliverReady.catch((error) => {
    preloadFailed = true;
    console.error('bridge_preload_failed', error);
    server.drain();
    process.exit(1);
  });
  return deliverReady;
};

const host = process.env.DATA_AGENT_BIND_HOST ?? '127.0.0.1';
const server = createDeliveryServer(
  apiUrl,
  token,
  async (...args) => {
    installShutdownHandlers();
    return (await startPreload())(...args);
  },
  process.env.DATA_AGENT_FAULT ?? '',
  {
    isHealthy: () => !preloadFailed,
    onHealthOk: () => {
      if (!deliverReady && !shuttingDown) setImmediate(startPreload);
    },
  },
);
server.listen(port, host, () => {
  console.log('startup service=bridge stage=listening elapsed_ms=' + Math.round(performance.now() - started) + ' port=' + port);
  // 若外部未立即发起 /health 探测，1 秒后自动触发后台预热以保证空闲预热与导入故障检测仍生效。
  preloadTimer = setTimeout(startPreload, 1000);
  preloadTimer.unref();
});
