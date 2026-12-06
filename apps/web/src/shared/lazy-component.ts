import { lazy, useState, type ComponentType } from "react";

export type PreloadableComponent<P extends object> = {
  preload: () => Promise<void>;
  useComponent: () => ComponentType<P>;
};

// 若分包在挂载前已预热完成，首帧直接使用同步组件避免 Suspense 闪烁；
// 挂载后锁定该实例首次选中的组件类型，防止分包就绪后组件类型切换触发子树卸载与滚动/焦点丢失。
export function createPreloadableComponent<P extends object>(
  loader: () => Promise<ComponentType<P>>,
): PreloadableComponent<P> {
  let loaded: ComponentType<P> | null = null;
  let pending: Promise<{ default: ComponentType<P> }> | null = null;

  const load = () => {
    if (!pending) {
      pending = loader().then(component => {
        loaded = component;
        return { default: component };
      }).catch(error => {
        // 瞬态网络故障时不永久缓存失败的 Promise，允许重试重新拉取分包。
        pending = null;
        throw error;
      });
    }
    return pending;
  };

  const Lazy = lazy(load);

  return {
    preload: () => load().then(() => {}),
    useComponent: () => useState<ComponentType<P>>(() => loaded ?? Lazy)[0],
  };
}
