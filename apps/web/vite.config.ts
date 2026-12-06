import { readdirSync, readFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { defineConfig, type Plugin } from "vite";

const webRoot = fileURLToPath(new URL(".", import.meta.url));
const repoRoot = resolve(webRoot, "../..");
const webSourceRoot = resolve(webRoot, "src");
const contractSchemaPath = resolve(repoRoot, "packages/contracts/schema.json");
const sharedApiPath = resolve(webSourceRoot, "shared/api.ts");

function collectSourceFiles(directory: string, out: string[] = []): string[] {
  for (const entry of readdirSync(directory, { withFileTypes: true })) {
    const fullPath = join(directory, entry.name);
    if (entry.isDirectory()) collectSourceFiles(fullPath, out);
    else if (fullPath.endsWith(".ts") || fullPath.endsWith(".tsx")) out.push(fullPath);
  }
  return out;
}

// 仅在浏览器构建/开发加载时裁剪未被引用的后端内部契约定义，
// 保持 packages/contracts/schema.json 单一真源且不修改保留定义的任何校验规则。
function collectUsedWebContracts(): Set<string> {
  const roots = new Set<string>(["AppError"]);
  const callPattern = /\b(api|decodeContract|validateContract)\b/g;

  for (const file of collectSourceFiles(webSourceRoot)) {
    const source = readFileSync(file, "utf8");
    let match: RegExpExecArray | null;
    callPattern.lastIndex = 0;
    while ((match = callPattern.exec(source)) !== null) {
      const fnName = match[1];
      const prefix = source.slice(Math.max(0, match.index - 24), match.index);
      if (/\bfunction\s+$/.test(prefix) || /\bimport\s+\{[^}]*$/.test(prefix) || /\.\s*$/.test(prefix)) {
        continue;
      }
      let cursor = match.index + fnName.length;
      while (cursor < source.length && /\s/.test(source[cursor])) cursor++;
      if (source[cursor] === "<") {
        let depth = 0;
        while (cursor < source.length) {
          const ch = source[cursor++];
          if (ch === "<") depth++;
          else if (ch === ">") {
            depth--;
            if (depth === 0) break;
          }
        }
        while (cursor < source.length && /\s/.test(source[cursor])) cursor++;
      }
      if (source[cursor] !== "(") continue;
      cursor++;
      while (cursor < source.length && /\s/.test(source[cursor])) cursor++;
      const quote = source[cursor];
      if (quote === '"' || quote === "'") {
        const end = source.indexOf(quote, cursor + 1);
        if (end > cursor + 1) {
          roots.add(source.slice(cursor + 1, end));
          continue;
        }
      }
      // shared/api.ts 内部泛型转发 decodeContract(schema, value) 由各静态调用点覆盖。
      if (file === sharedApiPath && fnName === "decodeContract" && source.slice(cursor).startsWith("schema")) {
        continue;
      }
      throw new Error(`无法静态确定契约名称（${file}）：禁止在前端传入动态契约名以防裁剪遗漏`);
    }
  }
  return roots;
}

function pruneWebContractSchema(): Plugin {
  return {
    name: "prune-web-contract-schema",
    enforce: "pre",
    load: {
      filter: { id: /packages\/contracts\/schema\.json(?:\?.*)?$/ },
      handler(id) {
        const cleanId = id.split("?", 1)[0];
        if (cleanId !== contractSchemaPath) return null;
        const fullSchema = JSON.parse(readFileSync(contractSchemaPath, "utf8")) as {
          $defs: Record<string, unknown>;
          [key: string]: unknown;
        };
        const defs = fullSchema.$defs;
        const roots = collectUsedWebContracts();
        const closure = new Set<string>();
        const queue = [...roots];
        while (queue.length > 0) {
          const name = queue.pop()!;
          if (closure.has(name)) continue;
          if (!Object.hasOwn(defs, name)) {
            throw new Error(`前端引用的契约 ${name} 不存在于 packages/contracts/schema.json`);
          }
          closure.add(name);
          const serialized = JSON.stringify(defs[name]);
          for (const refMatch of serialized.matchAll(/#\/\$defs\/([A-Za-z0-9_]+)/g)) {
            if (!closure.has(refMatch[1])) queue.push(refMatch[1]);
          }
        }
        const prunedDefs: Record<string, unknown> = {};
        for (const name of [...closure].sort()) {
          prunedDefs[name] = defs[name];
        }
        return JSON.stringify({ ...fullSchema, $defs: prunedDefs });
      },
    },
  };
}

export default defineConfig({
  plugins: [pruneWebContractSchema()],
  server: {
    host: "127.0.0.1",
    strictPort: true,
    proxy: {
      "/api": {
        target: process.env.DATA_AGENT_API_URL ?? "http://127.0.0.1:8780",
        rewrite: path => path.replace(/^\/api/, ""),
      },
    },
  },
  build: {
    rolldownOptions: {
      output: {
        codeSplitting: {
          groups: [
            {
              name: "vendor-react",
              test: /node_modules\/(?:react|react-dom|scheduler)\//,
              priority: 40,
            },
            {
              name: "vendor-contracts",
              test: /(?:node_modules\/(?:ajv|ajv-formats|fast-uri|json-schema-traverse|require-from-string)\/|packages\/contracts\/)/,
              priority: 35,
            },
            {
              name: "vendor-markdown",
              test: /node_modules\/(?:react-markdown|remark-|rehype-|micromark|mdast-|hast-|unist-|unified|vfile|property-information|markdown-table|decode-named-character-reference|character-entities|comma-separated-tokens|space-separated-tokens|ccount|devlop|escape-string-regexp|html-url-attributes|is-plain-obj|longest-streak|trim-lines|trough|bail|zwitch|estree-)/,
              priority: 30,
            },
          ],
        },
      },
    },
  },
});
