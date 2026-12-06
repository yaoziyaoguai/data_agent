import type { Root } from "mdast";

export type ObjectReferenceLabels = Readonly<Record<string, string>>;

type MarkdownNode = { type: string; value?: string; children?: MarkdownNode[] };

const tokenPattern = /[A-Za-z0-9_-]+(?:…|\.{3})?/g;
const ellipsisPattern = /^(.*?)(?:…|\.{3})$/;

function displayReference(
  value: string,
  labels: ObjectReferenceLabels,
  labelIds: string[],
  minTokenLength: number,
): string | undefined {
  if (value.length < minTokenLength) return;
  if (Object.hasOwn(labels, value)) return labels[value];
  const lastCode = value.charCodeAt(value.length - 1);
  // 只有以省略号“…”(0x2026)或“.”(0x2e)结尾的片段才可能是省略后的宿主引用。
  if (lastCode !== 0x2026 && lastCode !== 0x2e) return;
  const shortened = ellipsisPattern.exec(value)?.[1];
  // 只接回明确省略且能唯一定位的宿主引用；普通业务编号不按前缀猜测。
  if (!shortened || shortened.length < 8) return;
  let matched: string | undefined;
  for (const id of labelIds) {
    if (id.startsWith(shortened)) {
      if (matched !== undefined) return;
      matched = labels[id];
    }
  }
  return matched;
}

// 仅替换Markdown正文中的已知对象引用；SQL代码、链接地址及未知业务ID保持原文。
export function remarkObjectReferences(labels: ObjectReferenceLabels) {
  const labelIds = Object.keys(labels);
  if (labelIds.length === 0) {
    return function noopObjectReferencePlugin() {
      return function noopTransform(_tree: Root) {};
    };
  }
  let minTokenLength = 8;
  for (const id of labelIds) {
    if (id.length < minTokenLength) minTokenLength = id.length;
  }
  return function objectReferencePlugin() {
    return function transform(tree: Root) {
      const visit = (node: MarkdownNode) => {
        if (node.type === "code" || node.type === "html") return;
        if (node.type === "text" && node.value && node.value.length >= minTokenLength) {
          node.value = node.value.replace(
            tokenPattern,
            value => displayReference(value, labels, labelIds, minTokenLength) ?? value,
          );
        }
        if (!node.children) return;
        node.children = node.children.map(child => {
          if (child.type === "inlineCode") {
            const label = displayReference(child.value ?? "", labels, labelIds, minTokenLength);
            return label ? { type: "text", value: label } : child;
          }
          visit(child);
          return child;
        });
      };
      visit(tree);
    };
  };
}
