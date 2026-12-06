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
    let mut checked_strict: HashSet<String> = HashSet::new();
    let mut snapshot_by_fp: HashMap<String, Value> = HashMap::new();
    for qid in qids {
        let query = match loaded_queries.get(qid) {
            Some(query) => query.clone(),
            None => queries::read_in_tx(tx, ctx, qid).await?,
        };
        let refs = &query["knowledge_refs"];
        let non_empty = refs.as_array().is_some_and(|items| !items.is_empty());
        if non_empty {
            let fp = fingerprint(refs);
            if check_strict_revocation && checked_strict.insert(fp.clone()) {
                match super::super::knowledge::check_refs_in_tx(tx, ctx, refs).await {
                    Ok(()) => {}
                    // 语义版本漂移不隐藏已存图表数据（04切片7）；撤权/停用/删除仍整份限制。
                    Err(error)
                        if matches!(
                            error.code,
                            "stale_context" | "stale_knowledge" | "invalid_input"
                        ) => {}
                    Err(error) => return Err(error),
                }
            }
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

/// 展示路径并发拉取去重后的可用图表结果：依赖过期的图表省略，撤权类失败上抛整份限制。
pub(super) async fn fetch_display_charts(
    pool: &MySqlPool,
    ctx: &AccessContext,
    charts: &Value,
    prepared: &PreparedCharts,
    checked: &super::super::context_authority::CheckedTextResults,
) -> Result<Vec<Value>> {
    let chart_items = charts.as_array().ok_or(Error::new("invalid_input"))?;
    if chart_items.is_empty() {
        return Ok(Vec::new());
    }
    let mut seen = HashSet::new();
    let mut to_fetch = Vec::new();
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
            Ok(()) => to_fetch.push(qid.to_owned()),
            Err(error) if matches!(error.code, "forbidden" | "not_available") => {
                return Err(error);
            }
            Err(error) if expired_source(&error) => {}
            Err(error) => return Err(error),
        }
    }
    let mut results = BTreeMap::new();
    if to_fetch.len() == 1 {
        let qid = &to_fetch[0];
        let query = prepared
            .queries
            .get(qid)
            .ok_or(Error::new("not_available"))?;
        match super::super::query_workflow::fetch_saved_results_for_query(
            pool,
            ctx,
            query,
            prepared.snapshots.get(qid),
            false,
        )
        .await
        {
            Ok(saved) => {
                results.insert(qid.clone(), saved);
            }
            Err(error) if expired_source(&error) => {}
            Err(error) => return Err(error),
        }
    } else if to_fetch.len() > 1 {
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
                    false,
                )
                .await;
                (qid, fetched)
            });
        }
        while let Some(joined) = set.join_next().await {
            let (qid, fetched) = joined.map_err(|_| Error::new("unavailable"))?;
            match fetched {
                Ok(saved) => {
                    results.insert(qid, saved);
                }
                Err(error) if expired_source(&error) => {}
                Err(error) => return Err(error),
            }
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
