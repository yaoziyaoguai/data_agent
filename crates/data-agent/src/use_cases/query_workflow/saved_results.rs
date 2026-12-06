use super::*;
use crate::contracts;
use std::collections::{BTreeSet, HashMap};

pub async fn results(
    pool: &MySqlPool,
    ctx: &AccessContext,
    qid: &str,
    cursor: Option<&str>,
) -> Result<crate::contracts::generated::QueryResults> {
    serde_json::from_value(results_value(pool, ctx, qid, cursor).await?)
        .map_err(|_| Error::new("result_unavailable"))
}

pub async fn results_value(
    pool: &MySqlPool,
    ctx: &AccessContext,
    qid: &str,
    cursor: Option<&str>,
) -> Result<Value> {
    results_with(pool, ctx, qid, cursor, false).await
}

// 批量校验多条查询结果的本地归属、会话可见性与知识引用，避免逐条开事务和重复查库。
pub(in crate::use_cases) async fn check_local_result_authorities_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    keys: &[super::super::context_authority::ResultKey],
) -> Result<HashMap<super::super::context_authority::ResultKey, bool>> {
    check_local_result_authorities_with_known_cid_in_tx(tx, ctx, keys, None).await
}

// 当调用方已在同事务核实某会话可读且全部结果均属该会话时，跳过重复 visible_ids_in_tx 查库。
pub(in crate::use_cases) async fn check_local_result_authorities_with_known_cid_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    keys: &[super::super::context_authority::ResultKey],
    known_visible_cid: Option<&str>,
) -> Result<HashMap<super::super::context_authority::ResultKey, bool>> {
    let mut verdicts = HashMap::with_capacity(keys.len());
    if keys.is_empty() {
        return Ok(verdicts);
    }
    let qids: Vec<String> = keys
        .iter()
        .map(|(qid, _, _)| qid.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let loaded = queries::read_map_in_tx(tx, ctx, &qids).await?;
    let extra_cids: Vec<String> = loaded
        .values()
        .filter(|q| q["execution_state"] == "succeeded")
        .filter_map(|q| q["conversation_id"].as_str())
        .filter(|cid| known_visible_cid != Some(*cid))
        .map(str::to_owned)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut visible = if extra_cids.is_empty() {
        std::collections::HashSet::new()
    } else {
        conversations::visible_ids_in_tx(tx, ctx, &extra_cids).await?
    };
    if let Some(cid) = known_visible_cid {
        visible.insert(cid.to_owned());
    }
    let mut ref_cache: HashMap<(String, bool), bool> = HashMap::new();
    for key in keys {
        let (qid, result_ref, historical) = key;
        let Some(query) = loaded.get(qid) else {
            verdicts.insert(key.clone(), false);
            continue;
        };
        let readable = query["conversation_id"]
            .as_str()
            .is_some_and(|cid| visible.contains(cid));
        if !readable
            || query["execution_state"] != "succeeded"
            || query["result_ref"].as_str() != Some(result_ref.as_str())
        {
            verdicts.insert(key.clone(), false);
            continue;
        }
        let allowed = check_query_refs_cached_in_tx(
            tx,
            ctx,
            &query["knowledge_refs"],
            *historical,
            &mut ref_cache,
        )
        .await?;
        verdicts.insert(key.clone(), allowed);
    }
    Ok(verdicts)
}

pub(in crate::use_cases) async fn check_local_result_authorities(
    pool: &MySqlPool,
    ctx: &AccessContext,
    keys: &[super::super::context_authority::ResultKey],
) -> Result<HashMap<super::super::context_authority::ResultKey, bool>> {
    if keys.is_empty() {
        return Ok(HashMap::new());
    }
    let mut tx = AppTx::begin(pool).await?;
    let verdicts = check_local_result_authorities_in_tx(&mut tx, ctx, keys).await?;
    tx.commit().await?;
    Ok(verdicts)
}

pub(super) async fn check_query_refs_cached_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    refs: &Value,
    historical: bool,
    cache: &mut HashMap<(String, bool), bool>,
) -> Result<bool> {
    if refs.as_array().is_some_and(Vec::is_empty) {
        return Ok(true);
    }
    let key = (crate::types::fingerprint(refs), historical);
    if let Some(&allowed) = cache.get(&key) {
        return Ok(allowed);
    }
    let outcome = if historical {
        super::super::knowledge::history_check_refs_in_tx(tx, ctx, refs).await
    } else {
        super::super::knowledge::check_refs_in_tx(tx, ctx, refs).await
    };
    let allowed = match outcome {
        Ok(()) => true,
        Err(error)
            if super::super::personal_assets::unavailable_text(&error)
                || error.code == "invalid_evidence" =>
        {
            false
        }
        Err(error) => return Err(error),
    };
    cache.insert(key, allowed);
    Ok(allowed)
}

struct PreparedResultsRead {
    query: Value,
    snapshot: Option<Value>,
}

// 单次读取结果页前的完整授权与语义快照准备：
// 严格路径（history_refs=false）在成功查询与平台核权通过时，只做 1 次 check_refs_in_tx
// （严格校验通过数学上蕴含 check_delivered_refs_in_tx），消除 4 次重复知识遍历；
// 任意失败或非成功态均回落完整 protect_text 路径以保持 100% 一致的错误码语义。
async fn prepare_results_read(
    pool: &MySqlPool,
    ctx: &AccessContext,
    qid: &str,
    history_refs: bool,
) -> Result<PreparedResultsRead> {
    if !history_refs {
        let mut tx = AppTx::begin(pool).await?;
        let query = queries::read_in_tx(&mut tx, ctx, qid).await?;
        let cid = query["conversation_id"]
            .as_str()
            .ok_or(Error::new("not_available"))?
            .to_owned();
        conversations::assert_readable_in_tx(&mut tx, ctx, &cid).await?;
        tx.commit().await?;
        if query["execution_state"] == "succeeded"
            && let Some(result_ref) = query["result_ref"].as_str()
            && queries::platform::result_authority(qid, &ctx.user_id, result_ref)
                .await
                .is_ok()
        {
            let mut tx = AppTx::begin(pool).await?;
            conversations::assert_readable_in_tx(&mut tx, ctx, &cid).await?;
            let v = queries::read_in_tx(&mut tx, ctx, qid).await?;
            if v["execution_state"] == "succeeded"
                && v["result_ref"].as_str() == Some(result_ref)
                && super::super::knowledge::check_refs_in_tx(&mut tx, ctx, &v["knowledge_refs"])
                    .await
                    .is_ok()
            {
                let snapshot = if v["knowledge_refs"]
                    .as_array()
                    .is_some_and(|refs| !refs.is_empty())
                {
                    Some(
                        knowledge::semantic_snapshot_in_tx(&mut tx, ctx, &v["knowledge_refs"])
                            .await?,
                    )
                } else {
                    None
                };
                tx.commit().await?;
                return Ok(PreparedResultsRead { query: v, snapshot });
            }
            tx.commit().await?;
        }
    }
    let (cid, checked) = check_single_query_authority(pool, ctx, qid).await?;
    prepare_results_read_with_checked(pool, ctx, &cid, qid, history_refs, &checked).await
}

async fn prepare_results_read_with_checked(
    pool: &MySqlPool,
    ctx: &AccessContext,
    cid: &str,
    qid: &str,
    history_refs: bool,
    checked: &super::super::context_authority::CheckedTextResults,
) -> Result<PreparedResultsRead> {
    let mut tx = AppTx::begin(pool).await?;
    conversations::assert_readable_in_tx(&mut tx, ctx, cid).await?;
    let v = queries::read_in_tx(&mut tx, ctx, qid).await?;
    finish_prepare_results_read_in_tx(tx, ctx, cid, qid, v, history_refs, checked).await
}

async fn finish_prepare_results_read_in_tx(
    mut tx: AppTx<'_>,
    ctx: &AccessContext,
    cid: &str,
    qid: &str,
    mut v: Value,
    history_refs: bool,
    checked: &super::super::context_authority::CheckedTextResults,
) -> Result<PreparedResultsRead> {
    let strict_fast_ok = if !history_refs
        && v["execution_state"] == "succeeded"
        && checked.allows_query(qid)
        && super::super::context_authority::from_sources(&v)
            .is_ok_and(|auth| checked.allows(&auth, false))
    {
        // check_refs_in_tx 严格强于 check_delivered_refs_in_tx，通过即无需重复 protect_text。
        super::super::knowledge::check_refs_in_tx(&mut tx, ctx, &v["knowledge_refs"])
            .await
            .is_ok()
    } else {
        false
    };
    if !strict_fast_ok {
        protect_text_in_tx(&mut tx, ctx, cid, &mut v, checked).await?;
        if v["text_unavailable"] == true {
            tx.commit().await?;
            if v["execution_state"] == "succeeded" {
                let result = v["result_ref"]
                    .as_str()
                    .ok_or(Error::new("result_unavailable"))?;
                match checked.platform_verdict(qid, result) {
                    Some(None) => {}
                    Some(Some(code)) => return Err(Error::new(code)),
                    None => queries::platform::result_authority(qid, &ctx.user_id, result).await?,
                }
            }
            return Err(Error::new("stale_context"));
        }
        if v["execution_state"] != "succeeded" {
            tx.commit().await?;
            return Err(Error::new("result_unavailable"));
        }
        if history_refs {
            super::super::knowledge::history_check_refs_in_tx(&mut tx, ctx, &v["knowledge_refs"])
                .await?;
        } else {
            super::super::knowledge::check_refs_in_tx(&mut tx, ctx, &v["knowledge_refs"]).await?;
        }
    }
    let snapshot = if v["knowledge_refs"]
        .as_array()
        .is_some_and(|refs| !refs.is_empty())
    {
        Some(knowledge::semantic_snapshot_in_tx(&mut tx, ctx, &v["knowledge_refs"]).await?)
    } else {
        None
    };
    tx.commit().await?;
    Ok(PreparedResultsRead { query: v, snapshot })
}

fn annotate_page_columns(query: &Value, result: &mut Value, snapshot: Option<&Value>) {
    if let (Some(snapshot), Some(refs), Some(sql), Some(columns)) = (
        snapshot,
        query["knowledge_refs"]
            .as_array()
            .filter(|refs| !refs.is_empty()),
        query["sql"].as_str(),
        result["columns"].as_array_mut(),
    ) {
        queries::annotate_result_columns(sql, columns, snapshot, refs);
    }
}

async fn results_with(
    pool: &MySqlPool,
    ctx: &AccessContext,
    qid: &str,
    cursor: Option<&str>,
    history_refs: bool,
) -> Result<Value> {
    if !history_refs {
        let mut tx = AppTx::begin(pool).await?;
        let query = queries::read_in_tx(&mut tx, ctx, qid).await?;
        let cid = query["conversation_id"]
            .as_str()
            .ok_or(Error::new("not_available"))?
            .to_owned();
        conversations::assert_readable_in_tx(&mut tx, ctx, &cid).await?;
        tx.commit().await?;
        if query["execution_state"] == "succeeded"
            && let Some(result_ref) = query["result_ref"].as_str()
        {
            // 并发重叠平台权限核验与结果页拉取，先裁决权限并在新事务复核会话/知识引用后再消费页正文。
            let page_req = json!({"query_id":qid,"owner_id":ctx.user_id,"cursor":cursor});
            let (auth_res, page_res) = tokio::join!(
                queries::platform::result_authority(qid, &ctx.user_id, result_ref),
                queries::platform::saved_result_page(&page_req)
            );
            if auth_res.is_ok() {
                let mut tx = AppTx::begin(pool).await?;
                conversations::assert_readable_in_tx(&mut tx, ctx, &cid).await?;
                let v = queries::read_in_tx(&mut tx, ctx, qid).await?;
                if v["execution_state"] == "succeeded"
                    && v["result_ref"].as_str() == Some(result_ref)
                    && super::super::knowledge::check_refs_in_tx(&mut tx, ctx, &v["knowledge_refs"])
                        .await
                        .is_ok()
                {
                    let snapshot = if v["knowledge_refs"]
                        .as_array()
                        .is_some_and(|refs| !refs.is_empty())
                    {
                        Some(
                            knowledge::semantic_snapshot_in_tx(&mut tx, ctx, &v["knowledge_refs"])
                                .await?,
                        )
                    } else {
                        None
                    };
                    tx.commit().await?;
                    let mut result = page_res?;
                    contracts::validate("QueryResults", &result)?;
                    if result["query_id"] != qid || result["result_ref"] != v["result_ref"] {
                        return Err(Error::new("result_unavailable"));
                    }
                    result["statistics"] = queries::page_statistics(&result)?;
                    annotate_page_columns(&v, &mut result, snapshot.as_ref());
                    return Ok(result);
                }
                tx.commit().await?;
            }
        }
    }
    let prepared = prepare_results_read(pool, ctx, qid, history_refs).await?;
    fetch_single_result_page(
        ctx,
        qid,
        &prepared.query,
        prepared.snapshot.as_ref(),
        cursor,
    )
    .await
}

async fn fetch_single_result_page(
    ctx: &AccessContext,
    qid: &str,
    query: &Value,
    snapshot: Option<&Value>,
    cursor: Option<&str>,
) -> Result<Value> {
    let mut result = queries::platform::saved_result_page(
        &json!({"query_id":qid,"owner_id":ctx.user_id,"cursor":cursor}),
    )
    .await?;
    contracts::validate("QueryResults", &result)?;
    if result["query_id"] != qid || result["result_ref"] != query["result_ref"] {
        return Err(Error::new("result_unavailable"));
    }
    result["statistics"] = queries::page_statistics(&result)?;
    annotate_page_columns(query, &mut result, snapshot);
    Ok(result)
}

/// Agent读取投影沿用完整结果页的鉴权、来源和版本检查。
pub async fn agent_results(
    pool: &MySqlPool,
    ctx: &AccessContext,
    qid: &str,
    input: &Value,
) -> Result<Value> {
    let cell_cursor = input["row_index"].as_u64().map(|row| row.to_string());
    let cursor = if input["view"] == "cell" {
        cell_cursor.as_deref()
    } else {
        input["cursor"].as_str()
    };
    let result = results_with(pool, ctx, qid, cursor, false).await?;
    queries::agent_result_page(&result, input)
}

// get_query 工具热路径：复用 preflight 已查证的 text_results 与同事务内 read_with_confirmation，
// 同会话查询直接在同一事务内完成知识核验与语义快照加载，省去一次事务开关与重复读表。
pub(in crate::use_cases) async fn agent_results_for_tool(
    pool: &MySqlPool,
    ctx: &AccessContext,
    cid: &str,
    qid: &str,
    message_id: &str,
    input: &Value,
    checked: &mut super::super::context_authority::CheckedTextResults,
) -> Result<Option<Value>> {
    let mut tx = AppTx::begin(pool).await?;
    let (query, confirmation_message_id) =
        queries::read_with_confirmation_in_tx(&mut tx, ctx, qid).await?;
    let query_cid = query["conversation_id"]
        .as_str()
        .ok_or(Error::new("not_available"))?
        .to_owned();
    conversations::assert_readable_in_tx(&mut tx, ctx, &query_cid).await?;
    if query["execution_state"] != "succeeded"
        || confirmation_message_id.as_deref() == Some(message_id)
    {
        tx.commit().await?;
        return Ok(None);
    }
    let cell_cursor = input["row_index"].as_u64().map(|row| row.to_string());
    let cursor = if input["view"] == "cell" {
        cell_cursor.as_deref()
    } else {
        input["cursor"].as_str()
    };
    // 同会话查询直接复用当前事务；跨会话查询提交后补核目标查询权限再读快照。
    let prepared_res = if query_cid == cid {
        finish_prepare_results_read_in_tx(tx, ctx, &query_cid, qid, query, false, checked).await
    } else {
        tx.commit().await?;
        let (_, extra) = check_single_query_authority(pool, ctx, qid).await?;
        checked.extend(extra);
        prepare_results_read_with_checked(pool, ctx, &query_cid, qid, false, checked).await
    };
    let fetched = async {
        let prepared = prepared_res?;
        let page = fetch_single_result_page(
            ctx,
            qid,
            &prepared.query,
            prepared.snapshot.as_ref(),
            cursor,
        )
        .await?;
        queries::agent_result_page(&page, input)
    }
    .await;
    match fetched {
        Ok(v) => Ok(Some(v)),
        Err(error) if error.code == "forbidden" => Err(error),
        Err(error) => Ok(Some(json!({"error": error.code}))),
    }
}

pub async fn result_authority(
    pool: &MySqlPool,
    ctx: &AccessContext,
    qid: &str,
    result_ref: &str,
) -> Result<()> {
    let (cid, checked) = check_single_query_authority(pool, ctx, qid).await?;
    let mut tx = AppTx::begin(pool).await?;
    let query = queries::read_in_tx(&mut tx, ctx, qid).await?;
    validate_loaded_text_in_tx(&mut tx, ctx, &cid, &query, &checked).await?;
    if query["execution_state"] != "succeeded" || query["result_ref"].as_str() != Some(result_ref) {
        return Err(Error::new("result_unavailable"));
    }
    tx.commit().await?;
    match checked.platform_verdict(qid, result_ref) {
        Some(None) => Ok(()),
        Some(Some(code)) => Err(Error::new(code)),
        None => queries::platform::result_authority(qid, &ctx.user_id, result_ref).await,
    }
}

/// 核对结果出处和现有平台访问。已保存的历史正文只免除结果 TTL。
pub(in crate::use_cases) async fn check_result_authority(
    pool: &MySqlPool,
    ctx: &AccessContext,
    qid: &str,
    result_ref: &str,
    historical: bool,
) -> Result<()> {
    let mut tx = AppTx::begin(pool).await?;
    let query = queries::read_in_tx(&mut tx, ctx, qid).await?;
    conversations::assert_readable_in_tx(
        &mut tx,
        ctx,
        query["conversation_id"]
            .as_str()
            .ok_or(Error::new("not_available"))?,
    )
    .await?;
    if query["execution_state"] != "succeeded" || query["result_ref"].as_str() != Some(result_ref) {
        return Err(Error::new(if historical {
            "invalid_evidence"
        } else {
            "result_unavailable"
        }));
    }
    if historical {
        super::super::knowledge::history_check_refs_in_tx(&mut tx, ctx, &query["knowledge_refs"])
            .await?;
    } else {
        super::super::knowledge::check_refs_in_tx(&mut tx, ctx, &query["knowledge_refs"]).await?;
    }
    tx.commit().await?;
    match queries::platform::result_authority(qid, &ctx.user_id, result_ref).await {
        Err(error) if historical && error.code == "result_expired" => Ok(()),
        result => result,
    }
}

pub(in crate::use_cases) async fn result_state_authority(
    pool: &MySqlPool,
    ctx: &AccessContext,
    qid: &str,
    reference: &str,
) -> Result<()> {
    check_result_authority(pool, ctx, qid, reference, false).await
}

/// 读取已保存页不会创建新查询；每一页复用正常结果读取的当前授权与依据检查。
pub async fn collect_saved_results(
    pool: &MySqlPool,
    ctx: &AccessContext,
    qid: &str,
) -> Result<Value> {
    collect_saved_results_with(pool, ctx, qid, true).await
}

/// 展示路径的已存结果收集（04切片7）：图表数据按结果状态授权交付，不做正文
/// 严格核验——查询正文曾依赖的其他结果过期只影响口径说明，不隐藏本结果数据；
/// 撤权类仍由结果状态授权拒绝。保存/采用路径继续用collect_saved_results。
pub async fn collect_saved_results_for_display(
    pool: &MySqlPool,
    ctx: &AccessContext,
    qid: &str,
) -> Result<Value> {
    collect_saved_results_with(pool, ctx, qid, false).await
}

async fn collect_saved_results_with(
    pool: &MySqlPool,
    ctx: &AccessContext,
    qid: &str,
    strict_text: bool,
) -> Result<Value> {
    let prepared = prepare_results_read(pool, ctx, qid, !strict_text).await?;
    fetch_saved_results_for_query(
        pool,
        ctx,
        &prepared.query,
        prepared.snapshot.as_ref(),
        strict_text,
    )
    .await
}

// 供报表展示/保存与取证保存复用：调用方已完成本请求内权威核验与语义快照加载，
// 此处只拉取分页、合并、计算统计、标注列信息并在多页拉取后复核平台权限。
pub(in crate::use_cases) async fn fetch_saved_results_for_query(
    pool: &MySqlPool,
    ctx: &AccessContext,
    query: &Value,
    snapshot: Option<&Value>,
    strict_text: bool,
) -> Result<Value> {
    let qid = query["id"]
        .as_str()
        .ok_or(Error::new("result_unavailable"))?;
    let mut pages = Vec::new();
    let mut cursor = None;
    let mut received_bytes = 0_usize;
    for _ in 0..queries::SAVED_RESULT_MAX_PAGES {
        let page = queries::platform::saved_result_page(
            &json!({"query_id":qid,"owner_id":ctx.user_id,"cursor":cursor}),
        )
        .await?;
        contracts::validate("QueryResults", &page)?;
        if page["query_id"] != qid
            || page["result_ref"] != query["result_ref"]
            || page["fetched_offset"].as_str() != Some(cursor.as_deref().unwrap_or("0"))
            || pages.first().is_some_and(|first: &Value| {
                [
                    "columns",
                    "result_ref",
                    "source",
                    "data_freshness",
                    "saved_row_count",
                    "saved_result_complete",
                    "truncated",
                ]
                .iter()
                .any(|key| page[*key] != first[*key])
            })
        {
            return Err(Error::new("result_unavailable"));
        }
        received_bytes = received_bytes
            .checked_add(
                serde_json::to_vec(&page)
                    .map_err(|_| Error::new("result_unavailable"))?
                    .len(),
            )
            .ok_or(Error::new("request_too_large"))?;
        if received_bytes > queries::SAVED_RESULT_LIMIT {
            return Err(Error::new("request_too_large"));
        }
        cursor = queries::saved_result_next_cursor(&page)?;
        pages.push(page);
        if cursor.is_none() {
            let mut result = queries::merge_saved_result_pages(qid, &pages)?;
            annotate_page_columns(query, &mut result, snapshot);
            if snapshot.is_some()
                && serde_json::to_vec(&result)
                    .map_err(|_| Error::new("result_unavailable"))?
                    .len()
                    > queries::SAVED_RESULT_LIMIT
            {
                return Err(Error::new("request_too_large"));
            }
            contracts::validate("QueryResults", &result)?;
            if pages.len() > 1 {
                let reference = result["result_ref"]
                    .as_str()
                    .ok_or(Error::new("result_unavailable"))?;
                if strict_text {
                    result_authority(pool, ctx, qid, reference).await?;
                } else if let Err(error) =
                    check_result_authority(pool, ctx, qid, reference, false).await
                    && !matches!(
                        error.code,
                        "stale_context" | "stale_knowledge" | "invalid_input"
                    )
                {
                    return Err(error);
                }
            }
            return Ok(result);
        }
    }
    Err(Error::new("request_too_large"))
}
