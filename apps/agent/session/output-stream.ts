// 只合并 Pi 已产生的文本事件；不改变模型循环、消息边界或恢复身份。
// 首帧经微任务零延迟刷出以消除首字等待；后续增量在写请求在途时自动合批，保序且降低本地 HTTP 往返。
const MAX_CHUNK_UNITS = 2048;
const BATCH_WINDOW_MS = 30;

export function outputStream(write: (sequence: string, text: string) => Promise<unknown>) {
  let sequence = 0;
  let buffer = "";
  let timer: ReturnType<typeof setTimeout> | undefined;
  let microtaskScheduled = false;
  let pending = Promise.resolve();
  let inFlight = 0;
  let lastFlushedAt = 0;
  let messageHasEmitted = false;
  let closed = false;

  const schedule = (delayMs: number) => {
    if (closed || !buffer || timer !== undefined || microtaskScheduled) return;
    if (delayMs === 0) {
      // 首帧使用微任务立即触发，同步循环内仍合批为 1 次写入，同时消除 setTimeout(0) 的 1ms 定时抖动。
      microtaskScheduled = true;
      queueMicrotask(() => {
        if (!microtaskScheduled) return;
        microtaskScheduled = false;
        flush();
      });
      return;
    }
    timer = setTimeout(flush, delayMs);
  };

  const flush = () => {
    clearTimeout(timer);
    timer = undefined;
    microtaskScheduled = false;
    if (!buffer || closed) return;
    const text = buffer;
    buffer = "";
    const next = String(++sequence);
    messageHasEmitted = true;
    lastFlushedAt = Date.now();
    inFlight++;
    pending = pending.then(async () => {
      try {
        await write(next, text);
      } finally {
        inFlight--;
        if (inFlight === 0 && buffer && !closed && timer === undefined && !microtaskScheduled) {
          const remaining = Math.max(0, BATCH_WINDOW_MS - (Date.now() - lastFlushedAt));
          schedule(messageHasEmitted ? remaining : 0);
        }
      }
    });
    // SDK 订阅回调不能 await；交付和关闭仍会等待这条队列。
    void pending.catch(() => {});
  };

  return {
    startMessage() {
      flush();
      messageHasEmitted = false;
      return sequence + 1;
    },
    append(delta: string) {
      if (closed || !delta) return;
      if (buffer.length + delta.length < MAX_CHUNK_UNITS) {
        buffer += delta;
      } else {
        // 仅在跨分片上限时按码点切分，保持 Unicode 代理对完整并低于 AppendOutput 上限。
        for (const character of delta) {
          buffer += character;
          if (buffer.length >= MAX_CHUNK_UNITS) flush();
        }
      }
      if (!buffer) return;
      // 有写入在途时先在缓冲合批，待在途请求返回后统一刷出；空闲时首帧微任务即发，后续按微批窗口合批。
      if (inFlight === 0) {
        schedule(messageHasEmitted ? BATCH_WINDOW_MS : 0);
      }
    },
    async drain() {
      flush();
      const lastSequence = sequence;
      await pending;
      return lastSequence;
    },
    async close() {
      closed = true;
      clearTimeout(timer);
      timer = undefined;
      microtaskScheduled = false;
      buffer = "";
      await pending.catch(() => {});
    },
  };
}
