use super::{control_projection, protect_text_in_tx, saved_results::check_query_refs_cached_in_tx};
use crate::{
    modules::{analysis, conversations, queries},
    persistence::AppTx,
    types::{AccessContext, Error, Result, epoch, fingerprint},
};
use serde_json::Value;
use sqlx::MySqlPool;
use std::collections::{BTreeSet, HashMap, HashSet};

struct ResultCheckCandidate {
    qid: String,
    result_ref: String,
    local_strict: bool,
    // None 表示严格已通过而暂未单独查历史；仅在平台返回 result_expired 时补核历史引用。
    local_historical: Option<bool>,
    knowledge_refs: Value,
}

async fn check_loaded_queries_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    cid: &str,
    rows: Vec<Value>,
) -> Result<(Vec<ResultCheckCandidate>, Vec<(String, String, Value)>)> {
    let mut conditions_cache: HashSet<(String, u64)> = HashSet::new();
    let mut ref_cache: HashMap<(String, bool), bool> = HashMap::new();
    let mut candidates = Vec::new();
    let mut unexecuted = Vec::new();
    for query in rows {
        let task_id = query["task_id"]
            .as_str()
            .ok_or(Error::new("invalid_input"))?;
        let cond_ver = epoch(
            query["condition_version"]
                .as_str()
                .ok_or(Error::new("invalid_input"))?,
        )?;
        let cond_key = (task_id.to_owned(), cond_ver);
        if conditions_cache.insert(cond_key) {
            analysis::read_evidence_conditions_in_tx(tx, ctx, cid, task_id, cond_ver).await?;
        }
        if ctx.table_access.is_some()
            && query["result_ref"].is_null()
            && let (Some(id), Some(sql)) = (query["id"].as_str(), query["sql"].as_str())
        {
            unexecuted.push((id.to_owned(), sql.to_owned(), query["parameters"].clone()));
        }
        if let (Some(qid), Some(result_ref)) = (query["id"].as_str(), query["result_ref"].as_str())
        {
            let (local_strict, local_historical) = if query["execution_state"] == "succeeded" {
                let strict = check_query_refs_cached_in_tx(
                    tx,
                    ctx,
                    &query["knowledge_refs"],
                    false,
                    &mut ref_cache,
                )
                .await?;
                // 严格引用已通过时无需立即做历史引用遍历；若后续平台返回 result_expired 再补核。
                let historical = if strict {
                    None
                } else {
                    Some(
                        check_query_refs_cached_in_tx(
                            tx,
                            ctx,
                            &query["knowledge_refs"],
                            true,
                            &mut ref_cache,
                        )
                        .await?,
                    )
                };
                (strict, historical)
            } else {
                (false, Some(false))
            };
            candidates.push(ResultCheckCandidate {
                qid: qid.to_owned(),
                result_ref: result_ref.to_owned(),
                local_strict,
                local_historical,
                knowledge_refs: query["knowledge_refs"].clone(),
            });
        }
    }
    Ok((candidates, unexecuted))
}

async fn finish_text_results_check(
    pool: &MySqlPool,
    ctx: &AccessContext,
    candidates: Vec<ResultCheckCandidate>,
    unexecuted: Vec<(String, String, Value)>,
) -> Result<super::super::context_authority::CheckedTextResults> {
    let mut checked = super::super::context_authority::CheckedTextResults::default();
    let pairs: Vec<(String, String)> = candidates
        .iter()
        .filter(|c| c.local_strict || c.local_historical == Some(true))
        .map(|c| (c.qid.clone(), c.result_ref.clone()))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if !pairs.is_empty() {
        let verdicts =
            super::super::context_authority::check_platform_authorities(&ctx.user_id, &pairs).await;
        for ((qid, result_ref), verdict) in verdicts {
            match verdict {
                Ok(()) => checked.record_platform_verdict(&qid, &result_ref, None),
                Err(error)
                    if super::super::personal_assets::unavailable_text(&error)
                        || error.code == "invalid_evidence" =>
                {
                    checked.record_platform_verdict(&qid, &result_ref, Some(error.code));
                }
                Err(error) => return Err(error),
            }
        }
    }
    // 严格引用原本通过、但平台结果已过期的少数查询补核一次历史引用。
    let mut deferred_hist: HashMap<String, bool> = HashMap::new();
    let expired_strict: Vec<&ResultCheckCandidate> = candidates
        .iter()
        .filter(|c| {
            c.local_historical.is_none()
                && checked.platform_verdict(&c.qid, &c.result_ref) == Some(Some("result_expired"))
        })
        .collect();
    if !expired_strict.is_empty() {
        let mut tx = AppTx::begin(pool).await?;
        let mut ref_cache = HashMap::new();
        for c in expired_strict {
            let ok = check_query_refs_cached_in_tx(
                &mut tx,
                ctx,
                &c.knowledge_refs,
                true,
                &mut ref_cache,
            )
            .await?;
            deferred_hist.insert(c.qid.clone(), ok);
        }
        tx.commit().await?;
    }
    for candidate in candidates {
        let platform = checked.platform_verdict(&candidate.qid, &candidate.result_ref);
        let strict_ok = candidate.local_strict && matches!(platform, Some(None));
        let hist_local = match candidate.local_historical {
            Some(v) => v,
            None if matches!(platform, Some(Some("result_expired"))) => {
                deferred_hist.get(&candidate.qid).copied().unwrap_or(false)
            }
            // 严格引用与平台均通过时允许历史位；若后续事务内并发改版触发历史回退，
            // protect_text_outcome_in_tx 仍会在提交前对该快照重跑 history_check_refs_in_tx。
            None => true,
        };
        let hist_ok = hist_local && matches!(platform, Some(None) | Some(Some("result_expired")));
        checked.record_checked_result(
            (candidate.qid.clone(), candidate.result_ref.clone(), false),
            strict_ok,
        );
        checked.record_checked_result((candidate.qid, candidate.result_ref, true), hist_ok);
    }
    if let Some(access) = ctx.table_access.as_deref() {
        let mut pending = Vec::new();
        for (id, sql, parameters) in unexecuted {
            if queries::is_table_free_select(&sql) {
                continue;
            }
            if access.unavailable {
                checked.record_denied_query(&id);
                continue;
            }
            pending.push((id, sql, parameters));
        }
        if pending.len() == 1 {
            let (id, sql, parameters) = &pending[0];
            match queries::platform::check_execution_access(ctx, sql, parameters).await {
                Ok(()) => {}
                Err(error)
                    if matches!(
                        error.code,
                        "sql_not_supported" | "forbidden" | "not_available"
                    ) =>
                {
                    checked.record_denied_query(id);
                }
                Err(error) => return Err(error),
            }
        } else if pending.len() > 1 {
            let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(8));
            let mut set = tokio::task::JoinSet::new();
            for (id, sql, parameters) in pending {
                let semaphore = semaphore.clone();
                let ctx = ctx.clone();
                set.spawn(async move {
                    let _permit = semaphore.acquire_owned().await;
                    let outcome =
                        queries::platform::check_execution_access(&ctx, &sql, &parameters).await;
                    (id, outcome)
                });
            }
            while let Some(joined) = set.join_next().await {
                let (id, outcome) = joined.map_err(|_| Error::new("unavailable"))?;
                match outcome {
                    Ok(()) => {}
                    Err(error)
                        if matches!(
                            error.code,
                            "sql_not_supported" | "forbidden" | "not_available"
                        ) =>
                    {
                        checked.record_denied_query(&id);
                    }
                    Err(error) => return Err(error),
                }
            }
        }
    }
    Ok(checked)
}

pub(super) async fn check_single_query_authority(
    pool: &MySqlPool,
    ctx: &AccessContext,
    qid: &str,
) -> Result<(String, super::super::context_authority::CheckedTextResults)> {
    let mut tx = AppTx::begin(pool).await?;
    let query = queries::read_in_tx(&mut tx, ctx, qid).await?;
    let cid = query["conversation_id"]
        .as_str()
        .ok_or(Error::new("not_available"))?
        .to_owned();
    conversations::assert_readable_in_tx(&mut tx, ctx, &cid).await?;
    let (candidates, unexecuted) =
        check_loaded_queries_in_tx(&mut tx, ctx, &cid, vec![query]).await?;
    tx.commit().await?;
    let checked = finish_text_results_check(pool, ctx, candidates, unexecuted).await?;
    Ok((cid, checked))
}

pub async fn check_text_results(
    pool: &MySqlPool,
    ctx: &AccessContext,
    cid: &str,
    qid: Option<&str>,
) -> Result<super::super::context_authority::CheckedTextResults> {
    let mut tx = AppTx::begin(pool).await?;
    conversations::assert_readable_in_tx(&mut tx, ctx, cid).await?;
    let rows = if let Some(target) = qid {
        match queries::read_in_tx(&mut tx, ctx, target).await {
            Ok(query) if query["conversation_id"] == cid => vec![query],
            Ok(_) => Vec::new(),
            Err(error) if error.code == "not_available" => Vec::new(),
            Err(error) => return Err(error),
        }
    } else {
        queries::list_in_tx(&mut tx, cid).await?
    };
    let (candidates, unexecuted) = check_loaded_queries_in_tx(&mut tx, ctx, cid, rows).await?;
    tx.commit().await?;
    finish_text_results_check(pool, ctx, candidates, unexecuted).await
}

// 同事务内对共享相同 knowledge_refs 的多条查询去重严格交付校验，绝不跨请求或跨事务缓存。
pub(super) async fn protect_text_with_cache_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    cid: &str,
    query: &mut Value,
    checked: &super::super::context_authority::CheckedTextResults,
    strict_refs_cache: &mut HashMap<String, Option<&'static str>>,
) -> Result<()> {
    if let Some(qid) = query["id"].as_str()
        && !checked.allows_query(qid)
    {
        *query = control_projection(query.clone())?;
        return Ok(());
    }
    let authority = super::super::context_authority::from_sources(query)?;
    let strict_err = if !checked.allows(&authority, false) {
        Some("stale_context")
    } else if query["knowledge_refs"]
        .as_array()
        .is_some_and(Vec::is_empty)
    {
        None
    } else {
        let key = fingerprint(&query["knowledge_refs"]);
        if let Some(&cached) = strict_refs_cache.get(&key) {
            cached
        } else {
            let outcome = super::super::context_authority::validate_in_tx(
                tx,
                ctx,
                &authority,
                super::super::context_authority::AuthorityUse::Text(checked),
            )
            .await;
            let code = match outcome {
                Ok(_) => None,
                Err(error)
                    if matches!(
                        error.code,
                        "stale_context"
                            | "stale_knowledge"
                            | "invalid_input"
                            | "forbidden"
                            | "not_available"
                    ) =>
                {
                    Some(error.code)
                }
                Err(error) => return Err(error),
            };
            strict_refs_cache.insert(key, code);
            code
        }
    };
    match strict_err {
        None => Ok(()),
        Some("forbidden" | "not_available") => {
            *query = control_projection(query.clone())?;
            Ok(())
        }
        Some(_) => {
            protect_text_in_tx(tx, ctx, cid, query, checked).await?;
            Ok(())
        }
    }
}
