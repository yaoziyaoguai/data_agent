import { memo, Suspense } from "react";
import { createPreloadableComponent } from "./lazy-component.ts";
import type { MarkdownContentProps } from "./MarkdownRenderer.tsx";

const markdownRenderer = createPreloadableComponent<MarkdownContentProps>(() =>
  import("./MarkdownRenderer.tsx").then(module => module.MarkdownRenderer),
);

export const preloadMarkdownRenderer = markdownRenderer.preload;

export const MarkdownContent = memo(function MarkdownContent(props: MarkdownContentProps) {
  const Renderer = markdownRenderer.useComponent();
  // 渲染器尚未就绪时不回退显示原始 Markdown 文本，防止未脱敏技术标识短暂闪现。
  return (
    <Suspense fallback={<div className={"markdown-content " + (props.className ?? "")} aria-busy="true" />}>
      <Renderer {...props} />
    </Suspense>
  );
});
