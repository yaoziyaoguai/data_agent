use super::{expired_source, text};
use crate::{
    modules::{knowledge, queries},
    persistence::AppTx,
    types::{AccessContext, Error, Result, fingerprint},
};
use serde_json::Value;
use sqlx::MySqlPool;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

pub(super) struct PreparedCharts {
    pub queries: HashMap<String, Value>,
    pub snapshots: HashMap<String, Value>,
}

pub(in crate::use_cases) struct PreparedReportSources {
    pub(super) evidence: Value,
    pub(super) adopted: Value,
    pub(super) prepared_charts: PreparedCharts,
}

pub(super) async fn finish_validate_report_sources(
    pool: &MySqlPool,
    ctx: &AccessContext,
    input: &Value,
    prepared: PreparedReportSources,
    checked_text: &mut super::super::context_authority::CheckedTextResults,
) -> Result<Value> {
    let PreparedReportSources {
        evidence,
        adopted,
        prepared_charts,
    } = prepared;
    let mut pairs = Vec::new();
    let mut seen_pairs = BTreeSet::new();
    for reference in adopted["result_dependencies"]
        .as_array()
        .ok_or(Error::new("invalid_input"))?
    {
        let qid = text(reference, "query_id")?.to_owned();
        let result_ref = text(reference, "result_ref")?.to_owned();
        if seen_pairs.insert((qid.clone(), result_ref.clone())) {
            pairs.push((qid, result_ref));
        }
    }
    // 并发重叠平台权限核验与图表结果拉取，先裁决全部权限再消费图表，减少一轮平台 RTT。
    let (verdicts, charts_outcome) = tokio::join!(
        super::super::context_authority::check_platform_authorities(&ctx.user_id, &pairs),
        fetch_save_charts(pool, ctx, &input["charts"], &prepared_charts)
    );
    for (qid, result_ref) in &pairs {
        match verdicts.get(&(qid.clone(), result_ref.clone())) {
            Some(Ok(())) => checked_text.record_result(qid, result_ref),
            Some(Err(error))
                if super::super::personal_assets::unavailable_text(error)
                    || error.code == "invalid_evidence" =>
            {
                checked_text.record_platform_verdict(qid, result_ref, Some(error.code));
                checked_text.record_checked_result((qid.clone(), result_ref.clone(), false), false);
                return Err(Error::new("stale_context"));
            }
            Some(Err(error)) => return Err(Error::new(error.code)),
            None => return Err(Error::new("unavailable")),
        }
    }
    charts_outcome?;
    Ok(evidence)
}

impl PreparedCharts {
    pub fn empty() -> Self {
        Self {
            queries: HashMap::new(),
            snapshots: HashMap::new(),
        }
    }
}

fn chart_query_ids(adopted: &Value, charts: &Value) -> Result<Vec<String>> {
    let chart_items = charts.as_array().ok_or(Error::new("invalid_input"))?;
    if chart_items.is_empty() {
        return Ok(Vec::new());
    }
    let dependencies = adopted["result_dependencies"]
        .as_array()
        .ok_or(Error::new("invalid_input"))?;
    let mut unique = BTreeSet::new();
    let mut ordered = Vec::new();
    for chart in chart_items {
        if !dependencies
            .iter()
            .any(|r| r["query_id"] == chart["query_id"] && r["result_ref"] == chart["result_ref"])
        {
            return Err(Error::new("invalid_evidence"));
        }
        let qid = text(chart, "query_id")?.to_owned();
        if unique.insert(qid.clone()) {
            ordered.push(qid);
        }
    }
    Ok(ordered)
}

async fn load_chart_snapshots_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    qids: &[String],
    loaded_queries: &HashMap<String, Value>,
    check_strict_revocation: bool,
) -> Result<PreparedCharts> {
    if qids.is_empty() {
        return Ok(PreparedCharts::empty());
    }
    let mut prepared = PreparedCharts::empty();
    let mut unique_strict_refs: Vec<Value> = Vec::new();
    let mut seen_strict_refs: HashSet<String> = HashSet::new();
    let mut snapshot_by_fp: HashMap<String, Value> = HashMap::new();
    for qid in qids {
        let query = match loaded_queries.get(qid) {
            Some(query) => query.clone(),
            None => queries::read_in_tx(tx, ctx, qid).await?,
        };
        let refs = &query["knowledge_refs"];
        if let Some(items) = refs.as_array().filter(|items| !items.is_empty()) {
            if check_strict_revocation {
                for r in items {
                    if seen_strict_refs.insert(fingerprint(r)) {
                        unique_strict_refs.push(r.clone());
                    }
                }
            }
            let fp = fingerprint(refs);
            let snapshot = if let Some(snapshot) = snapshot_by_fp.get(&fp) {
                snapshot.clone()
            } else {
                let loaded = knowledge::semantic_snapshot_in_tx(tx, ctx, refs).await?;
                snapshot_by_fp.insert(fp, loaded.clone());
                loaded
            };
            prepared.snapshots.insert(qid.clone(), snapshot);
        }
        prepared.queries.insert(qid.clone(), query);
    }
    // 合并全部图表查询的去重知识引用单批核验；仅当遇版本漂移时回落逐条，确保单条旧版不遮蔽另一条撤权。
    if check_strict_revocation && !unique_strict_refs.is_empty() {
        match super::super::knowledge::check_refs_in_tx(
            tx,
            ctx,
            &Value::Array(unique_strict_refs.clone()),
        )
        .await
        {
            Ok(()) => {}
            Err(error)
                if matches!(
                    error.code,
                    "stale_context" | "stale_knowledge" | "invalid_input"
                ) =>
            {
                for r in unique_strict_refs {
                    match super::super::knowledge::check_refs_in_tx(tx, ctx, &Value::Array(vec![r]))
                        .await
                    {
                        Ok(()) => {}
                        Err(err)
                            if matches!(
                                err.code,
                                "stale_context" | "stale_knowledge" | "invalid_input"
                            ) => {}
                        Err(err) => return Err(err),
                    }
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(prepared)
}

pub(super) async fn prepare_display_charts_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    adopted: &Value,
    charts: &Value,
    loaded_queries: &HashMap<String, Value>,
) -> Result<PreparedCharts> {
    let qids = chart_query_ids(adopted, charts)?;
    load_chart_snapshots_in_tx(tx, ctx, &qids, loaded_queries, true).await
}

pub(super) async fn prepare_save_charts_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    adopted: &Value,
    charts: &Value,
    loaded_queries: &HashMap<String, Value>,
) -> Result<PreparedCharts> {
    let qids = chart_query_ids(adopted, charts)?;
    load_chart_snapshots_in_tx(tx, ctx, &qids, loaded_queries, false).await
}

/// 并发预拉取全部图表去重后的只读查询结果（与 `/result-authority` 重叠执行以消除一轮平台 RTT）。
/// 所有结果仅在 `finalize_display_charts` 按已核平台权限过滤后才允许交付。
pub(super) async fn prefetch_display_charts(
    pool: &MySqlPool,
    ctx: &AccessContext,
    charts: &Value,
    prepared: &PreparedCharts,
) -> HashMap<String, Result<Value>> {
    let mut prefetched = HashMap::new();
    let Some(chart_items) = charts.as_array() else {
        return prefetched;
    };
    if chart_items.is_empty() || prepared.queries.is_empty() {
        return prefetched;
    }
    let mut seen = HashSet::new();
    let mut to_fetch = Vec::new();
    for chart in chart_items {
        if let Some(qid) = chart["query_id"].as_str()
            && prepared.queries.contains_key(qid)
            && seen.insert(qid.to_owned())
        {
            to_fetch.push(qid.to_owned());
        }
    }
    if to_fetch.len() == 1 {
        let qid = to_fetch.remove(0);
        let query = &prepared.queries[&qid];
        let fetched = super::super::query_workflow::fetch_saved_results_for_query(
            pool,
            ctx,
            query,
            prepared.snapshots.get(&qid),
            false,
        )
        .await;
        prefetched.insert(qid, fetched);
    } else if to_fetch.len() > 1 {
        let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(8));
        let mut set = tokio::task::JoinSet::new();
        for qid in to_fetch {
            let query = prepared.queries[&qid].clone();
            let snapshot = prepared.snapshots.get(&qid).cloned();
            let pool = pool.clone();
            let ctx = ctx.clone();
            let semaphore = semaphore.clone();
            set.spawn(async move {
                let _permit = semaphore.acquire_owned().await;
                let fetched = super::super::query_workflow::fetch_saved_results_for_query(
                    &pool,
                    &ctx,
                    &query,
                    snapshot.as_ref(),
                    false,
                )
                .await;
                (qid, fetched)
            });
        }
        while let Some(joined) = set.join_next().await {
            if let Ok((qid, fetched)) = joined {
                prefetched.insert(qid, fetched);
            }
        }
    }
    prefetched
}

/// 展示路径按已核平台权限过滤预拉取图表结果：依赖过期的图表省略，撤权类失败上抛整份限制。
pub(super) async fn finalize_display_charts(
    ctx: &AccessContext,
    charts: &Value,
    prepared: &PreparedCharts,
    checked: &super::super::context_authority::CheckedTextResults,
    mut prefetched: HashMap<String, Result<Value>>,
) -> Result<Vec<Value>> {
    let chart_items = charts.as_array().ok_or(Error::new("invalid_input"))?;
    if chart_items.is_empty() {
        return Ok(Vec::new());
    }
    let mut seen = HashSet::new();
    let mut results = BTreeMap::new();
    for chart in chart_items {
        let qid = text(chart, "query_id")?;
        if !seen.insert(qid.to_owned()) {
            continue;
        }
        let result_ref = text(chart, "result_ref")?;
        let verdict = match checked.platform_verdict(qid, result_ref) {
            Some(None) => Ok(()),
            Some(Some(code)) => Err(Error::new(code)),
            None => queries::platform::result_authority(qid, &ctx.user_id, result_ref).await,
        };
        match verdict {
            Ok(()) => {
                let fetched = prefetched.remove(qid).ok_or(Error::new("unavailable"))?;
                match fetched {
                    Ok(saved) => {
                        results.insert(qid.to_owned(), saved);
                    }
                    Err(error) if expired_source(&error) => {}
                    Err(error) => return Err(error),
                }
            }
            Err(error) if matches!(error.code, "forbidden" | "not_available") => {
                return Err(error);
            }
            Err(error) if expired_source(&error) => {}
            Err(error) => return Err(error),
        }
    }
    for chart in chart_items {
        let qid = text(chart, "query_id")?;
        if let Some(saved) = results.get(qid) {
            let query = prepared
                .queries
                .get(qid)
                .ok_or(Error::new("not_available"))?;
            queries::validate_report_chart(chart, query, saved)?;
        }
    }
    Ok(results.into_values().collect())
}

/// 保存路径并发拉取去重后的全部图表结果并校验图表定义，不重复触发 query_workflow::read。
pub(super) async fn fetch_save_charts(
    pool: &MySqlPool,
    ctx: &AccessContext,
    charts: &Value,
    prepared: &PreparedCharts,
) -> Result<Vec<Value>> {
    let chart_items = charts.as_array().ok_or(Error::new("invalid_input"))?;
    if chart_items.is_empty() {
        return Ok(Vec::new());
    }
    let mut seen = HashSet::new();
    let mut to_fetch = Vec::new();
    for chart in chart_items {
        let qid = text(chart, "query_id")?;
        if seen.insert(qid.to_owned()) {
            to_fetch.push(qid.to_owned());
        }
    }
    let mut results = BTreeMap::new();
    if to_fetch.len() == 1 {
        let qid = &to_fetch[0];
        let query = prepared
            .queries
            .get(qid)
            .ok_or(Error::new("not_available"))?;
        let saved = super::super::query_workflow::fetch_saved_results_for_query(
            pool,
            ctx,
            query,
            prepared.snapshots.get(qid),
            true,
        )
        .await?;
        results.insert(qid.clone(), saved);
    } else {
        let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(8));
        let mut set = tokio::task::JoinSet::new();
        for qid in to_fetch {
            let query = prepared
                .queries
                .get(&qid)
                .ok_or(Error::new("not_available"))?
                .clone();
            let snapshot = prepared.snapshots.get(&qid).cloned();
            let pool = pool.clone();
            let ctx = ctx.clone();
            let semaphore = semaphore.clone();
            set.spawn(async move {
                let _permit = semaphore.acquire_owned().await;
                let fetched = super::super::query_workflow::fetch_saved_results_for_query(
                    &pool,
                    &ctx,
                    &query,
                    snapshot.as_ref(),
                    true,
                )
                .await;
                (qid, fetched)
            });
        }
        while let Some(joined) = set.join_next().await {
            let (qid, fetched) = joined.map_err(|_| Error::new("unavailable"))?;
            results.insert(qid, fetched?);
        }
    }
    for chart in chart_items {
        let qid = text(chart, "query_id")?;
        let query = prepared
            .queries
            .get(qid)
            .ok_or(Error::new("not_available"))?;
        queries::validate_report_chart(chart, query, &results[qid])?;
    }
    Ok(results.into_values().collect())
}
