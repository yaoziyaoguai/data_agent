import { lookup } from "node:dns/promises";
import { BlockList, isIP } from "node:net";
import { Agent, ProxyAgent, fetch as httpFetch } from "undici";

const denied = new BlockList();
for (const [network, prefix] of [
  ["0.0.0.0", 8],
  ["10.0.0.0", 8],
  ["100.64.0.0", 10],
  ["127.0.0.0", 8],
  ["169.254.0.0", 16],
  ["172.16.0.0", 12],
  ["192.0.0.0", 24],
  ["192.0.2.0", 24],
  ["192.168.0.0", 16],
  ["198.18.0.0", 15],
  ["198.51.100.0", 24],
  ["203.0.113.0", 24],
  ["224.0.0.0", 4],
  ["240.0.0.0", 4],
] as const)
  denied.addSubnet(network, prefix, "ipv4");
const globalV6 = new BlockList();
globalV6.addSubnet("2000::", 3, "ipv6");
for (const [network, prefix] of [
  ["2001::", 32],
  ["2001:db8::", 32],
  ["2002::", 16],
] as const)
  denied.addSubnet(network, prefix, "ipv6");
export function publicAddress(address: string): boolean {
  const family = isIP(address);
  return family === 4
    ? !denied.check(address, "ipv4")
    : family === 6 &&
        globalV6.check(address, "ipv6") &&
        !denied.check(address, "ipv6");
}

function bypassesProxy(hostname: string): boolean {
  const raw = process.env.NO_PROXY || process.env.no_proxy || "";
  if (!raw.trim()) return false;
  const host = hostname.toLowerCase();
  for (const item of raw.split(",")) {
    const entry = item.trim().toLowerCase().replace(/:\d+$/, "");
    if (!entry) continue;
    if (entry === "*") return true;
    const normalized = entry.startsWith(".") ? entry.slice(1) : entry;
    if (host === normalized || host.endsWith("." + normalized)) return true;
  }
  return false;
}

function httpsProxyUrl(hostname: string): string | undefined {
  if (bypassesProxy(hostname)) return undefined;
  const raw = (process.env.HTTPS_PROXY || process.env.https_proxy || "").trim();
  if (!raw) return undefined;
  const parsed = new URL(raw);
  if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
    throw new Error("provider_configuration_invalid");
  }
  return raw;
}

function createDispatcher(test: boolean, proxyUri: string | undefined) {
  return proxyUri
    ? new ProxyAgent({
        uri: proxyUri,
        headersTimeout: 0,
        bodyTimeout: 0,
      })
    : new Agent({
        // 由冻结profile的AbortSignal统一控制整次请求，避免底层300秒默认值提前截断；开启 HTTP/1.1 Keep-Alive 复用连接。
        headersTimeout: 0,
        bodyTimeout: 0,
        keepAliveTimeout: 30_000,
        keepAliveMaxTimeout: 60_000,
        pipelining: 1,
        connect: {
          autoSelectFamily: false,
          ...(test
            ? {}
            : {
                lookup: (hostname, options, callback) => {
                  void lookup(hostname, { all: true })
                    .then((addresses) => {
                      if (
                        !addresses.length ||
                        addresses.some((item) => !publicAddress(item.address))
                      ) {
                        callback(new Error("provider_endpoint_rejected"), [], undefined);
                        return;
                      }
                      const available = options.family
                        ? addresses.filter((item) => item.family === options.family)
                        : addresses;
                      if (!available.length) {
                        callback(new Error("provider_endpoint_rejected"), [], undefined);
                        return;
                      }
                      if (options.all) callback(null, available, undefined);
                      else callback(null, available[0].address, available[0].family);
                    })
                    .catch(() =>
                      callback(new Error("provider_endpoint_unavailable"), [], undefined),
                    );
                },
              }),
        },
      });
}

function buildEndpoint(
  base: URL,
  proxyUri: string | undefined,
  dispatcher: Agent | ProxyAgent,
  close: () => Promise<void>,
) {
  return {
    fetch: (async (input, init) => {
      const targetUrl = input instanceof Request ? input.url : String(input);
      if (proxyUri) {
        const target = new URL(targetUrl);
        if (target.origin !== base.origin) {
          throw new Error("provider_endpoint_rejected");
        }
        try {
          const addresses = await lookup(base.hostname, { all: true });
          if (addresses.some((item) => !publicAddress(item.address))) {
            throw new Error("provider_endpoint_rejected");
          }
        } catch (error) {
          if (
            error instanceof Error &&
            error.message === "provider_endpoint_rejected"
          ) {
            throw error;
          }
          // 纯代理环境本机无公网 DNS 时交由宿主显式配置的代理完成远端解析。
        }
      }
      return (await httpFetch(targetUrl, {
        method: init?.method,
        headers: Object.fromEntries(new Headers(init?.headers)),
        signal: init?.signal,
        body: init?.body as string | undefined,
        dispatcher,
        redirect: "error",
      })) as unknown as Response;
    }) satisfies typeof fetch,
    close,
  };
}

function validateEndpointUrl(baseUrl: string, protocolTest: boolean) {
  const base = new URL(baseUrl);
  const test =
    protocolTest && base.protocol === "http:" && base.hostname === "127.0.0.1";
  if (
    base.username ||
    base.password ||
    base.search ||
    base.hash ||
    (!test &&
      (base.protocol !== "https:" ||
        isIP(base.hostname.replace(/^\[|\]$/g, "")) ||
        base.hostname === "localhost" ||
        /\.(localhost|local)\.?$/i.test(base.hostname)))
  )
    throw new Error("provider_configuration_invalid");
  // 若宿主环境配置了 HTTPS_PROXY（如企业网络代理），尊重代理并继续对可解析公网地址执行 SSRF 校验。
  const proxyUri = test ? undefined : httpsProxyUrl(base.hostname);
  return { base, test, proxyUri };
}

// 进程级共享连接池（按 origin + 模式 + 代理配置隔离），避免同端点跨回合与跨消息重复 TCP/TLS 握手。
const sharedDispatchers = new Map<string, Agent | ProxyAgent>();

export function sharedProviderEndpoint(baseUrl: string, protocolTest: boolean) {
  const { base, test, proxyUri } = validateEndpointUrl(baseUrl, protocolTest);
  const key = `${base.origin}\0${test ? "1" : "0"}\0${proxyUri ?? ""}`;
  let dispatcher = sharedDispatchers.get(key);
  if (!dispatcher) {
    dispatcher = createDispatcher(test, proxyUri);
    sharedDispatchers.set(key, dispatcher);
    if (sharedDispatchers.size > 16) {
      const oldestKey = sharedDispatchers.keys().next().value;
      if (oldestKey !== undefined) {
        const oldest = sharedDispatchers.get(oldestKey);
        sharedDispatchers.delete(oldestKey);
        void oldest?.close();
      }
    }
  }
  return buildEndpoint(base, proxyUri, dispatcher, async () => {});
}

export function providerEndpoint(baseUrl: string, protocolTest: boolean) {
  const { base, test, proxyUri } = validateEndpointUrl(baseUrl, protocolTest);
  const dispatcher = createDispatcher(test, proxyUri);
  return buildEndpoint(base, proxyUri, dispatcher, () => dispatcher.close());
}
