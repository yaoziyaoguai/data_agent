mod chart_results;

use crate::{
    contracts::{self, generated::SaveAnalysisReport},
    modules::{analysis, conversations, queries},
    persistence::AppTx,
    types::{AccessContext, Error, Result, epoch, fingerprint},
};
use serde_json::{Value, json};
use sqlx::MySqlPool;
use std::collections::{BTreeSet, HashMap, HashSet};

pub(super) fn text<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value[key].as_str().ok_or(Error::new("invalid_input"))
}

// 撤权/删除/停用/越权或来源记录被改写：实际派生内容不允许借读取复活，
// 整份报告只返回状态与引用。
fn revoked_source(error: &Error) -> bool {
    matches!(
        error.code,
        "forbidden" | "not_available" | "stale_knowledge" | "stale_context" | "invalid_evidence"
    )
}

// 原始结果过期或暂不可读：只影响依赖该结果重建的图表/明细，不隐藏报告正文。
pub(super) fn expired_source(error: &Error) -> bool {
    matches!(error.code, "result_expired" | "result_unavailable")
}

pub fn sources(evidence: &Value) -> Result<Value> {
    let mut results = Vec::new();
    let mut knowledge = Vec::new();
    for item in evidence.as_array().ok_or(Error::new("invalid_evidence"))? {
        for (key, destination) in [
            ("result_dependencies", &mut results),
            ("knowledge_refs", &mut knowledge),
        ] {
            for reference in item["validated_sources"][key]
                .as_array()
                .ok_or(Error::new("invalid_evidence"))?
            {
                if !destination.contains(reference) {
                    destination.push(reference.clone());
                }
            }
        }
        // 条件中采用的定义也是正文来源，不能要求每条结论再次重复引用。
        for reference in item["conditions"]["knowledge_refs"]
            .as_array()
            .ok_or(Error::new("invalid_evidence"))?
        {
            if !knowledge.contains(reference) {
                knowledge.push(reference.clone());
            }
        }
    }
    Ok(json!({"result_dependencies":results,"knowledge_refs":knowledge}))
}

pub(super) fn evidence_authority(evidence: &Value) -> Result<Value> {
    super::context_authority::from_sources(&sources(evidence)?)
}

async fn load_evidence_queries_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    cid: &str,
    evidence: &[Value],
    verify_evidence_rows: bool,
) -> Result<HashMap<String, Value>> {
    let mut conditions_cache: HashMap<(String, u64), Value> = HashMap::new();
    let mut query_ids = BTreeSet::new();
    for item in evidence {
        let reference = &item["reference"];
        if reference["conversation_id"] != cid {
            return Err(Error::new("invalid_evidence"));
        }
        if verify_evidence_rows {
            let current =
                analysis::read_evidence_in_tx(tx, ctx, text(reference, "evidence_id")?).await?;
            if current != *item {
                return Err(Error::new("invalid_evidence"));
            }
        }
        let task_id = text(reference, "task_id")?;
        let cond_ver = epoch(text(reference, "condition_version")?)?;
        let cond_key = (task_id.to_owned(), cond_ver);
        let conditions = if let Some(cached) = conditions_cache.get(&cond_key) {
            cached
        } else {
            let loaded =
                analysis::read_evidence_conditions_in_tx(tx, ctx, cid, task_id, cond_ver).await?;
            conditions_cache.entry(cond_key).or_insert(loaded)
        };
        if *conditions != item["conditions"] {
            return Err(Error::new("invalid_evidence"));
        }
        for dependency in item["validated_sources"]["result_dependencies"]
            .as_array()
            .ok_or(Error::new("invalid_evidence"))?
        {
            query_ids.insert(text(dependency, "query_id")?.to_owned());
        }
    }
    let ids: Vec<String> = query_ids.into_iter().collect();
    let loaded = queries::read_map_in_tx(tx, ctx, &ids).await?;
    for item in evidence {
        let reference = &item["reference"];
        for dependency in item["validated_sources"]["result_dependencies"]
            .as_array()
            .ok_or(Error::new("invalid_evidence"))?
        {
            let qid = text(dependency, "query_id")?;
            let query = loaded.get(qid).ok_or(Error::new("not_available"))?;
            super::analysis_evidence::assert_query(query, cid, reference, dependency)?;
        }
    }
    Ok(loaded)
}

pub(super) async fn check_evidence_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    cid: &str,
    evidence: &Value,
    checked_text: &super::context_authority::CheckedTextResults,
) -> Result<Value> {
    let items = evidence.as_array().ok_or(Error::new("invalid_evidence"))?;
    let loaded = load_evidence_queries_in_tx(tx, ctx, cid, items, true).await?;
    if !loaded.is_empty() {
        conversations::assert_readable_in_tx(tx, ctx, cid).await?;
    }
    let mut authority = super::context_authority::empty();
    let mut all_refs = Vec::new();
    let mut seen_refs = HashSet::new();
    let mut push_refs = |refs: &Value| -> Result<()> {
        for r in refs.as_array().ok_or(Error::new("invalid_input"))? {
            if seen_refs.insert(fingerprint(r)) {
                all_refs.push(r.clone());
            }
        }
        Ok(())
    };
    // 每份依据分别核对原归属；报告所在任务不能把另一版本的查询改标为当前结果。
    for item in items {
        for dependency in item["validated_sources"]["result_dependencies"]
            .as_array()
            .ok_or(Error::new("invalid_evidence"))?
        {
            let qid = text(dependency, "query_id")?;
            let query = &loaded[qid];
            push_refs(&query["knowledge_refs"])?;
            if !checked_text.allows_query(qid) {
                return Err(Error::new("stale_context"));
            }
            let query_authority = super::context_authority::from_sources(query)?;
            if !checked_text.allows(&query_authority, false) {
                return Err(Error::new("stale_context"));
            }
            super::context_authority::merge(&mut authority, &query_authority)?;
        }
    }
    let adopted = sources(evidence)?;
    push_refs(&adopted["knowledge_refs"])?;
    // 汇总全部查询与依据的去重知识引用，单次批量校验，避免 2N+1 次重复查库。
    super::knowledge::check_refs_in_tx(tx, ctx, &Value::Array(all_refs)).await?;
    let selected = super::context_authority::from_sources(&adopted)?;
    if !checked_text.allows(&selected, false) {
        return Err(Error::new("stale_context"));
    }
    super::context_authority::merge(&mut authority, &selected)?;
    Ok(authority)
}

// 历史展示核验（04切片7）：已存报告在普通语义改版后仍完整展示。依据行必须
// 原样存在且归属不变；条件与结论引用的知识按记录版本存档读取，版本漂移不算
// 失效；查询依赖只核归属与形状。撤权、删除、停用仍按限制类失败整份隐藏。
async fn check_report_history_loaded_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    cid: &str,
    report: &Value,
    include_query_refs: bool,
) -> Result<(HashMap<String, Value>, Value)> {
    let items = report["evidence"]
        .as_array()
        .ok_or(Error::new("invalid_evidence"))?;
    let loaded = load_evidence_queries_in_tx(tx, ctx, cid, items, true).await?;
    let mut report_refs = Vec::new();
    let mut seen_report = HashSet::new();
    let mut all_refs = Vec::new();
    let mut seen_all = HashSet::new();
    let mut push_report = |refs: &Value| -> Result<()> {
        for r in refs.as_array().ok_or(Error::new("invalid_input"))? {
            let fp = fingerprint(r);
            if seen_report.insert(fp.clone()) {
                report_refs.push(r.clone());
            }
            if seen_all.insert(fp) {
                all_refs.push(r.clone());
            }
        }
        Ok(())
    };
    for item in items {
        push_report(&item["conditions"]["knowledge_refs"])?;
        push_report(&item["validated_sources"]["knowledge_refs"])?;
        for finding in item["findings"]
            .as_array()
            .ok_or(Error::new("invalid_evidence"))?
        {
            push_report(&finding["knowledge_refs"])?;
        }
    }
    if include_query_refs {
        for query in loaded.values() {
            for r in query["knowledge_refs"]
                .as_array()
                .ok_or(Error::new("invalid_input"))?
            {
                if seen_all.insert(fingerprint(r)) {
                    all_refs.push(r.clone());
                }
            }
        }
    }
    // 汇总整份报告的知识引用后单批核验，去重同对象与共享来源查询。
    super::knowledge::history_check_refs_in_tx(tx, ctx, &Value::Array(all_refs)).await?;
    Ok((loaded, Value::Array(report_refs)))
}

pub(super) async fn check_report_history_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    cid: &str,
    report: &Value,
) -> Result<()> {
    check_report_history_loaded_in_tx(tx, ctx, cid, report, false)
        .await
        .map(|_| ())
}

pub(super) use chart_results::PreparedReportSources;

pub(super) async fn prepare_sources_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    cid: &str,
    input: &Value,
) -> Result<PreparedReportSources> {
    analysis::assert_current_in_tx(
        tx,
        cid,
        text(input, "task_id")?,
        epoch(text(input, "condition_version")?)?,
    )
    .await?;
    let mut evidence_items = Vec::new();
    for id in input["evidence_ids"]
        .as_array()
        .ok_or(Error::new("invalid_input"))?
    {
        evidence_items.push(
            analysis::read_evidence_in_tx(tx, ctx, id.as_str().ok_or(Error::new("invalid_input"))?)
                .await?,
        );
    }
    // 刚在同事务内按 evidence_ids 读出依据行，跳过第二次重复读 analysis_evidence。
    let loaded = load_evidence_queries_in_tx(tx, ctx, cid, &evidence_items, false).await?;
    let evidence = json!(evidence_items);
    let adopted = sources(&evidence)?;
    let mut all_refs = Vec::new();
    let mut seen_refs = HashSet::new();
    for query in loaded.values() {
        for r in query["knowledge_refs"]
            .as_array()
            .ok_or(Error::new("invalid_input"))?
        {
            if seen_refs.insert(fingerprint(r)) {
                all_refs.push(r.clone());
            }
        }
    }
    for r in adopted["knowledge_refs"]
        .as_array()
        .ok_or(Error::new("invalid_input"))?
    {
        if seen_refs.insert(fingerprint(r)) {
            all_refs.push(r.clone());
        }
    }
    super::knowledge::check_refs_in_tx(tx, ctx, &Value::Array(all_refs)).await?;
    let prepared_charts =
        chart_results::prepare_save_charts_in_tx(tx, ctx, &adopted, &input["charts"], &loaded)
            .await?;
    Ok(PreparedReportSources {
        evidence,
        adopted,
        prepared_charts,
    })
}

pub(super) async fn finish_validate_sources(
    pool: &MySqlPool,
    ctx: &AccessContext,
    input: &Value,
    prepared: PreparedReportSources,
    checked_text: &mut super::context_authority::CheckedTextResults,
) -> Result<Value> {
    chart_results::finish_validate_report_sources(pool, ctx, input, prepared, checked_text).await
}

/// 读取已有依据与结果不会创建查询；网络检查在事务外，正式保存前重新核对同一引用。
pub async fn validate_sources(
    pool: &MySqlPool,
    ctx: &AccessContext,
    cid: &str,
    input: &Value,
    checked_text: &mut super::context_authority::CheckedTextResults,
) -> Result<Value> {
    let mut tx = AppTx::begin(pool).await?;
    conversations::assert_readable_in_tx(&mut tx, ctx, cid).await?;
    let prepared = prepare_sources_in_tx(&mut tx, ctx, cid, input).await?;
    tx.commit().await?;
    finish_validate_sources(pool, ctx, input, prepared, checked_text).await
}

pub struct ReportWrite<'a> {
    pub operation_id: &'a str,
    pub message_id: &'a str,
}

pub async fn save_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    conv: &crate::modules::conversations::LockedConversation,
    write: ReportWrite<'_>,
    input: &Value,
    evidence: &Value,
    checked_text: &super::context_authority::CheckedTextResults,
) -> Result<Value> {
    let cid = conv.id.as_str();
    let ReportWrite {
        operation_id: operation,
        message_id: message,
    } = write;
    let tasks = analysis::lock_tasks_in_tx(tx, cid).await?;
    check_evidence_in_tx(tx, ctx, cid, evidence, checked_text).await?;
    analysis::save_report_in_tx(
        tx,
        &tasks,
        ctx,
        operation,
        message,
        input,
        analysis::ReportSaveSources {
            evidence: evidence.as_array().ok_or(Error::new("invalid_evidence"))?,
        },
    )
    .await
}

pub async fn save(
    pool: &MySqlPool,
    ctx: &AccessContext,
    cid: &str,
    task: &str,
    input: SaveAnalysisReport,
    mut raw: Value,
) -> Result<Value> {
    if input.task_id != task {
        return Err(Error::new("invalid_input"));
    }
    let operation = input.operation_id;
    raw.as_object_mut()
        .ok_or(crate::types::Error::new("invalid_input"))?
        .remove("operation_id");
    let input = raw;
    let mut tx = AppTx::begin(pool).await?;
    conversations::lock_conversation_in_tx(&mut tx, ctx, cid).await?;
    if let Some(receipt) =
        analysis::report_receipt_in_tx(&mut tx, ctx, cid, &operation, &input).await?
    {
        tx.commit().await?;
        return Ok(receipt);
    }
    tx.commit().await?;
    let mut checked_text = super::context_authority::CheckedTextResults::default();
    let evidence = validate_sources(pool, ctx, cid, &input, &mut checked_text).await?;
    let message = text(&evidence[0], "source_message_id")?.to_owned();
    let mut tx = AppTx::begin(pool).await?;
    let conversation = conversations::lock_conversation_in_tx(&mut tx, ctx, cid).await?;
    let receipt = save_in_tx(
        &mut tx,
        ctx,
        &conversation,
        ReportWrite {
            operation_id: &operation,
            message_id: &message,
        },
        &input,
        &evidence,
        &checked_text,
    )
    .await?;
    let event_id = fingerprint(&json!({"analysis_report":operation,"owner":ctx.user_id}));
    conversations::append_event_in_tx(
        &mut tx,
        &conversation,
        &event_id,
        "analysis_report_saved",
        receipt.clone(),
    )
    .await?;
    tx.commit().await?;
    Ok(receipt)
}

fn changed(task: &Value, report: &Value) -> bool {
    task["condition_version"] != report["reference"]["condition_version"]
        || task["lifecycle"] != "active"
}

fn unavailable_view(reference: &Value) -> Value {
    json!({"status":"sources_unavailable","reference":reference})
}

/// 报告读取按具体用例固定用途（04切片7）：Web/报告页是history_display——已存
/// 内容在语义改版后仍完整，结果过期只省略受影响图表，撤权类整份限制；条件
/// 已变化的报告保留正文并标记condition_changed，不自动重跑。
async fn read_view(
    pool: &MySqlPool,
    ctx: &AccessContext,
    cid: &str,
    task_id: &str,
    with_chart_results: bool,
    checked_text: &mut super::context_authority::CheckedTextResults,
) -> Result<Value> {
    let mut tx = AppTx::begin(pool).await?;
    conversations::assert_readable_in_tx(&mut tx, ctx, cid).await?;
    let report = analysis::read_report_in_tx(&mut tx, ctx, cid, task_id).await?;
    let reference = report["reference"].clone();
    let (loaded_queries, report_history_refs) =
        match check_report_history_loaded_in_tx(&mut tx, ctx, cid, &report, true).await {
            Ok(loaded) => loaded,
            Err(error) if revoked_source(&error) => {
                tx.commit().await?;
                return Ok(unavailable_view(&reference));
            }
            Err(error) => return Err(error),
        };
    let projection = super::historical_analysis::report_projection_with_sources(&report)?;
    let no_charts = json!([]);
    let charts = if with_chart_results {
        &report["charts"]
    } else {
        &no_charts
    };
    let prepared_charts =
        if with_chart_results && charts.as_array().is_some_and(|items| !items.is_empty()) {
            let adopted = sources(&report["evidence"])?;
            match chart_results::prepare_display_charts_in_tx(
                &mut tx,
                ctx,
                &adopted,
                charts,
                &loaded_queries,
            )
            .await
            {
                Ok(prepared) => prepared,
                Err(error) if revoked_source(&error) => {
                    tx.commit().await?;
                    return Ok(unavailable_view(&reference));
                }
                Err(error) => return Err(error),
            }
        } else {
            chart_results::PreparedCharts::empty()
        };
    tx.commit().await?;

    // 并发重叠平台权限核验与只读图表结果预拉取；先完成全部权威判定，撤权立即整份隐藏、过期丢弃对应图表。
    let authority = &projection["actual_sources"]["authority"];
    let keys = super::context_authority::result_keys(authority, true)?;
    let mut pending_pairs = Vec::new();
    let mut seen_pairs = BTreeSet::new();
    for (qid, result_ref, _) in &keys {
        if checked_text.platform_verdict(qid, result_ref).is_none()
            && seen_pairs.insert((qid.clone(), result_ref.clone()))
        {
            pending_pairs.push((qid.clone(), result_ref.clone()));
        }
    }
    let (verdicts, prefetched_charts) = tokio::join!(
        super::context_authority::check_platform_authorities(&ctx.user_id, &pending_pairs),
        chart_results::prefetch_display_charts(pool, ctx, charts, &prepared_charts)
    );
    for ((qid, result_ref), verdict) in verdicts {
        match verdict {
            Ok(()) => checked_text.record_platform_verdict(&qid, &result_ref, None),
            Err(error)
                if super::personal_assets::unavailable_text(&error)
                    || error.code == "invalid_evidence" =>
            {
                checked_text.record_platform_verdict(&qid, &result_ref, Some(error.code));
            }
            Err(error) => return Err(error),
        }
    }
    for (qid, result_ref, historical) in keys {
        let local_ok = loaded_queries.get(&qid).is_some_and(|q| {
            q["execution_state"] == "succeeded"
                && q["result_ref"].as_str() == Some(result_ref.as_str())
        });
        let allowed = local_ok
            && match checked_text.platform_verdict(&qid, &result_ref) {
                Some(None) => true,
                Some(Some("result_expired")) => historical,
                _ => false,
            };
        checked_text.record_checked_result((qid, result_ref, historical), allowed);
    }
    if !checked_text.allows(authority, true) {
        return Ok(unavailable_view(&reference));
    }
    let chart_results = match chart_results::finalize_display_charts(
        ctx,
        charts,
        &prepared_charts,
        checked_text,
        prefetched_charts,
    )
    .await
    {
        Ok(results) => results,
        Err(error) if revoked_source(&error) => {
            return Ok(unavailable_view(&reference));
        }
        Err(error) => return Err(error),
    };
    let mut tx = AppTx::begin(pool).await?;
    conversations::assert_readable_in_tx(&mut tx, ctx, cid).await?;
    let latest = analysis::read_report_in_tx(&mut tx, ctx, cid, task_id).await?;
    if latest["reference"] != reference {
        return Err(Error::new("version_conflict"));
    }
    let changed = changed(
        &analysis::read_task_in_tx(&mut tx, cid, task_id).await?,
        &latest,
    );
    // 报告正文未变时，依据行、条件修订与已成功查询行均不可变，仅重核可变知识启停与撤权。
    let history_check = if latest == report {
        super::knowledge::history_check_refs_in_tx(&mut tx, ctx, &report_history_refs).await
    } else {
        check_report_history_in_tx(&mut tx, ctx, cid, &latest).await
    };
    if let Err(error) = history_check {
        tx.commit().await?;
        if revoked_source(&error) {
            return Ok(unavailable_view(&reference));
        }
        return Err(error);
    }
    if latest != report {
        let current_projection =
            super::historical_analysis::report_projection_with_sources(&latest)?;
        if current_projection != projection
            || !checked_text.allows(&current_projection["actual_sources"]["authority"], true)
        {
            return Err(Error::new("version_conflict"));
        }
    }
    tx.commit().await?;
    let status = if changed {
        "condition_changed"
    } else {
        "available"
    };
    Ok(json!({"status":status,"reference":reference,"report":report,"chart_results":chart_results}))
}

pub async fn read(
    pool: &MySqlPool,
    ctx: &AccessContext,
    cid: &str,
    task_id: &str,
) -> Result<Value> {
    let mut checked = super::context_authority::CheckedTextResults::default();
    read_view(pool, ctx, cid, task_id, true, &mut checked).await
}

fn report_page(view: &Value, input: &Value) -> Result<Value> {
    if view["status"] != "available" && view["status"] != "historical" {
        return Ok(json!({"page":view,"sources":null}));
    }
    if input.get("version").is_some() && input["version"] != view["reference"]["version"] {
        return Err(Error::new("version_conflict"));
    }
    let report = &view["report"];
    let page = if view["status"] == "historical" {
        json!({"status":"historical","reference":view["reference"],
            "historical_analysis":view["historical_analysis"]})
    } else {
        json!({"status":"available","reference":view["reference"],"title":report["title"],
            "evidence_ids":report["evidence"].as_array().ok_or(Error::new("invalid_evidence"))?.iter().map(|item|item["reference"]["evidence_id"].clone()).collect::<Vec<_>>(),
            "charts":report["charts"]})
    };
    let page = super::historical_analysis::content_page(
        page,
        report,
        input["offset"].as_u64().unwrap_or(0) as usize,
        input["limit"].as_u64().unwrap_or(4096) as usize,
    )?;
    contracts::validate("AnalysisReportPage", &page)?;
    Ok(
        json!({"page":page,"sources":if view["status"] == "historical" { Value::Null } else { sources(&report["evidence"])? }}),
    )
}

async fn historical_page(
    pool: &MySqlPool,
    ctx: &AccessContext,
    cid: &str,
    mut view: Value,
    input: &Value,
) -> Result<Value> {
    let mut tx = AppTx::begin(pool).await?;
    conversations::assert_readable_in_tx(&mut tx, ctx, cid).await?;
    check_report_history_in_tx(&mut tx, ctx, cid, &view["report"]).await?;
    view["historical_analysis"] =
        super::historical_analysis::report_projection_with_sources(&view["report"])?;
    tx.commit().await?;
    view["status"] = json!("historical");
    report_page(&view, input)
}

/// 当前报告沿严格核验；旧报告按历史用途交付保存时正文及原条件。
/// 历史引用只用于复述，不获得当前采用或执行资格。
pub async fn read_for_agent(
    pool: &MySqlPool,
    ctx: &AccessContext,
    cid: &str,
    input: &Value,
    checked_text: &mut super::context_authority::CheckedTextResults,
) -> Result<Value> {
    let view = read_view(pool, ctx, cid, text(input, "task_id")?, false, checked_text).await?;
    if view["status"] == "condition_changed" {
        return historical_page(pool, ctx, cid, view, input).await;
    }
    if view["status"] != "available" {
        return Ok(json!({"page":view,"sources":null}));
    }
    let mut tx = AppTx::begin(pool).await?;
    conversations::assert_readable_in_tx(&mut tx, ctx, cid).await?;
    let report = analysis::read_report_in_tx(&mut tx, ctx, cid, text(input, "task_id")?).await?;
    // 严格核验与交付正文保持同一修订：read_view提交后可能并发保存新修订（如
    // 仅改标题），及早按reference比对以version_conflict失败，不让核验与
    // include_authorities落在与拟交付正文不同的修订上（与库内既有竞态处理
    // 一致，04关闭审查修复）。
    if report["reference"] != view["reference"] {
        tx.commit().await?;
        return Err(Error::new("version_conflict"));
    }
    let authorities = evidence_authority(&report["evidence"]).map(|authority| [authority]);
    tx.commit().await?;
    let strict = match authorities {
        Ok(authorities) => {
            checked_text.include(pool, ctx, &authorities, false).await?;
            let mut tx = AppTx::begin(pool).await?;
            conversations::assert_readable_in_tx(&mut tx, ctx, cid).await?;
            let strict =
                check_evidence_in_tx(&mut tx, ctx, cid, &report["evidence"], checked_text).await;
            tx.commit().await?;
            strict
        }
        Err(error) => Err(error),
    };
    match strict {
        Ok(_) => report_page(&view, input),
        Err(error) if matches!(error.code, "stale_context" | "stale_knowledge") => {
            historical_page(pool, ctx, cid, view, input).await
        }
        Err(error) if revoked_source(&error) => {
            Ok(json!({"page":unavailable_view(&view["reference"]),"sources":null}))
        }
        Err(error) => Err(error),
    }
}

pub async fn assert_page_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    cid: &str,
    input: &Value,
    checked: &Value,
    checked_text: &super::context_authority::CheckedTextResults,
) -> Result<Value> {
    let page = &checked["page"];
    if page["status"] == "historical" {
        // 与事务外读取核对同一修订及实际页，防止分页期间换成另一份正文。
        let report = analysis::read_report_in_tx(tx, ctx, cid, text(input, "task_id")?).await?;
        let entry = &page["historical_analysis"];
        let projection = super::historical_analysis::report_projection_with_sources(&report)?;
        let expected = report_page(
            &json!({"status":"historical","historical_analysis":projection,
            "reference":report["reference"],"report":report}),
            input,
        )?;
        if expected != *checked {
            return Err(Error::new("version_conflict"));
        }
        check_report_history_in_tx(tx, ctx, cid, &report).await?;
        if !checked_text.allows(&entry["actual_sources"]["authority"], true) {
            return Err(Error::new("not_available"));
        }
        return Ok(super::historical_analysis::carrying(entry));
    }
    if page["status"] != "available" {
        return Ok(super::context_authority::empty());
    }
    let report = analysis::read_report_in_tx(tx, ctx, cid, text(input, "task_id")?).await?;
    let task = analysis::read_task_in_tx(tx, cid, text(input, "task_id")?).await?;
    if report["reference"] != page["reference"] || changed(&task, &report) {
        return Err(Error::new("version_conflict"));
    }
    let authority = check_evidence_in_tx(tx, ctx, cid, &report["evidence"], checked_text).await?;
    if sources(&report["evidence"])? != checked["sources"] {
        return Err(Error::new("invalid_evidence"));
    }
    Ok(authority)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_text_pages_preserve_unicode_and_bind_the_revision_with_a_byte_limit() {
        let reference = json!({"report_id":"report","conversation_id":"conversation","task_id":"task","condition_version":"1","version":"2"});
        let knowledge = json!({"object_id":"definition","version":"1","path":"body"});
        let evidence = json!({"schema_version":1,"data_range":"合成范围","conditions":{"time_start":null,"time_end":null,"timezone":"UTC","metric":null,"channel":null,"group_by":[],"filters":[],"knowledge_refs":[knowledge],"notes":""},
            "findings":[{"text":"🙂".repeat(8000),"calculation":"","limitations":[],"query_refs":[],"knowledge_refs":[knowledge],"figures":[]}],
            "validated_sources":{"result_dependencies":[],"query_coverage":[],"knowledge_refs":[knowledge]},
            "reference":{"evidence_id":"evidence","conversation_id":"conversation","task_id":"task","condition_version":"1","result_dependencies":[]},"source_message_id":"message"});
        let report = json!({"schema_version":1,"reference":reference,"title":"保留准确原值","charts":[],"evidence":[evidence],"created_at":"2026-10-13T00:00:00Z"});
        contracts::validate("AnalysisReport", &report).unwrap();
        let view = json!({"status":"available","reference":reference,"report":report});
        let mut offset = 0;
        let mut combined = String::new();
        loop {
            let checked = report_page(
                &view,
                &json!({"task_id":"task","version":"2","offset":offset,"limit":8192}),
            )
            .unwrap();
            let page = &checked["page"];
            assert!(serde_json::to_vec(page).unwrap().len() <= 23 * 1024);
            assert_eq!(checked["sources"]["knowledge_refs"], json!([knowledge]));
            combined.push_str(page["content_text"].as_str().unwrap());
            if page["content_page"]["complete"] == true {
                break;
            }
            let next = page["content_page"]["next_offset"].as_u64().unwrap();
            assert!(next > offset);
            offset = next;
        }
        assert_eq!(combined, serde_json::to_string(&report).unwrap());
        assert_eq!(
            report_page(&view, &json!({"task_id":"task","version":"1"}))
                .unwrap_err()
                .code,
            "version_conflict"
        );
        let unavailable = report_page(
            &json!({"status":"sources_unavailable","reference":reference}),
            &json!({"task_id":"task"}),
        )
        .unwrap();
        assert!(unavailable["page"].get("title").is_none());
        assert!(unavailable["sources"].is_null());
    }
}
