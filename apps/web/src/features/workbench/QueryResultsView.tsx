import { memo, useId, useState } from "react";
import type { QueryResults } from "../../../../../packages/contracts/generated/boundary.ts";

import { isResultIdentifier, QueryColumnStatistics, QueryCsvDownload, QueryResultTable } from "./QueryResultTable.tsx";
const columnLabel = (column: QueryResults["columns"][number]) => column.display_label ?? column.name;

// 只以返回的列类型构建候选；编号不作数值指标；若无常规分类列，允许文本型分组键（如 build_id）作图表分类。
export function chartColumns(result: QueryResults) {
  const rows = result.rows.slice(0, 10);
  const textColumns = result.columns.flatMap((column, index) =>
    ["text", "string", "date", "datetime", "timestamp"].includes(column.type) && rows.some(row => row[index] !== null) ? [index] : []);
  const primaryDimensions = textColumns.filter(index => !isResultIdentifier(result.columns[index].name));
  const dimensions = primaryDimensions.length > 0 ? primaryDimensions : textColumns;
  const measures = result.columns.flatMap((column, index) => {
    const values = rows.map(row => row[index]).filter(value => value !== null);
    return ["integer", "number"].includes(column.type) && !isResultIdentifier(column.name) && values.length > 0 && values.every(value => value.trim() !== "" && Number.isFinite(Number(value)) && Math.abs(Number(value)) <= Number.MAX_SAFE_INTEGER) ? [index] : [];
  });
  return { dimensions, measures };
}

export const QueryResultsView = memo(function QueryResultsView({ result, copiedSql, onCopySql, onShowSql, onOpenResults, onPrefetchResults }: {
  result: QueryResults;
  copiedSql?: boolean;
  onCopySql?: () => void;
  onShowSql: () => void;
  onOpenResults: () => void;
  onPrefetchResults?: () => void;
}) {
  const [mode, setMode] = useState<"table" | "chart">("table");
  const [dimension, setDimension] = useState<number | null>(null);
  const [measure, setMeasure] = useState<number | null>(null);
  const chartId = useId();
  const preview = result.rows.slice(0, 10);
  const { dimensions, measures } = chartColumns(result);
  const dimensionIndex = dimensions.includes(dimension ?? -1) ? dimension! : dimensions[0];
  const measureIndex = measures.includes(measure ?? -1) ? measure! : measures[0];
  const canChart = dimensionIndex !== undefined && measureIndex !== undefined;
  const moreRows = result.rows.length > preview.length || !!result.next_cursor || result.truncated;
  const values = canChart ? preview.map(row => row[measureIndex] === null ? null : Number(row[measureIndex])) : [];
  const low = Math.min(0, ...values.filter((value): value is number => value !== null));
  const high = Math.max(0, ...values.filter((value): value is number => value !== null));
  const range = high - low || 1;
  const zero = -low / range * 100;
  return <div className="result-panel">
    <div className="result-toolbar">
      <div className="segmented" aria-label="结果展示"><button aria-pressed={mode === "table" || !canChart} onClick={() => setMode("table")}>表格</button><button aria-pressed={mode === "chart" && canChart} disabled={!canChart} title={canChart ? "按分类和指标查看" : "当前结果缺少适合绘图的分类与数值指标"} onClick={() => setMode("chart")}>图表</button></div>
      <div className="result-actions">{onCopySql && <button type="button" className="text-link" aria-label="复制 SQL" title="复制 SQL 及绑定参数" onClick={onCopySql}>{copiedSql ? "已复制" : "复制 SQL"}</button>}<button type="button" className="text-link" onClick={onShowSql}>最终 SQL</button><button type="button" className="text-link" onMouseEnter={onPrefetchResults} onFocus={onPrefetchResults} onClick={onOpenResults}>查看完整表格</button><QueryCsvDownload queryId={result.query_id}/></div>
    </div>
    {result.truncated && <p className="result-limit">结果已截断：下载也仅包含平台当前保存的结果。</p>}
    {!result.truncated && !result.result_complete && !result.next_cursor && <p className="result-limit">平台返回部分结果，下载仅包含当前可用的数据。</p>}
    {mode === "table" || !canChart ? <QueryResultTable columns={result.columns} rows={preview}/> : <>
      <div className="chart-options"><label>分类<select aria-label="图表分类" value={dimensionIndex} onChange={event => setDimension(Number(event.target.value))}>{dimensions.map(index => <option key={index} value={index}>{columnLabel(result.columns[index])}</option>)}</select></label><label>指标<select aria-label="图表指标" value={measureIndex} onChange={event => setMeasure(Number(event.target.value))}>{measures.map(index => <option key={index} value={index}>{columnLabel(result.columns[index])}</option>)}</select></label></div>
      <div className="bar-chart" role="img" aria-labelledby={chartId}><p id={chartId}>{columnLabel(result.columns[dimensionIndex])} · {columnLabel(result.columns[measureIndex])}（字段原值）</p>{preview.map((row, index) => {
        const value = values[index];
        return <div className="chart-row" key={index}><span>{row[dimensionIndex] ?? "未填写"}</span><div className="chart-track"><span className="chart-zero" style={{ left: zero + "%" }}/>{value !== null && <i className={value < 0 ? "negative" : ""} style={{ left: (Math.min(0, value) - low) / range * 100 + "%", width: Math.abs(value) / range * 100 + "%" }}/>}</div><strong>{row[measureIndex] ?? "无数据"}</strong></div>;
      })}</div>
    </>}
    <QueryColumnStatistics columns={result.columns} statistics={result.statistics}/>
    <p className="result-caption">{moreRows ? `预览前 ${preview.length} 行 · 下载可查看更多数据` : `共 ${preview.length} 行`}{mode === "chart" && canChart ? " · 与表格相同范围" : ""}</p>
  </div>;
});
