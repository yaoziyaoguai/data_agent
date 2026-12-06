use crate::{
    contracts,
    modules::{analysis, conversations, knowledge, queries},
    persistence::AppTx,
    types::{AccessContext, Error, Result, epoch, fingerprint},
};
use serde_json::{Value, json};
use sqlx::MySqlPool;
use std::collections::{BTreeMap, HashMap, HashSet};

pub(super) struct PreparedEvidenceSources {
    references: BTreeMap<String, Value>,
    knowledge_refs: Vec<Value>,
    loaded: HashMap<String, Value>,
    snapshots: HashMap<String, Value>,
}

/// 结果读取在事务外；保存前再次核对本地归属、条件与引用，避免网络占用业务锁。
pub async fn validate_sources(
    pool: &MySqlPool,
    ctx: &AccessContext,
    cid: &str,
    message_id: &str,
    input: &Value,
    checked_text: &mut super::context_authority::CheckedTextResults,
) -> Result<Value> {
    validate_sources_and_results(pool, ctx, cid, message_id, input, checked_text)
        .await
        .map(|(sources, _)| sources)
}

pub(super) async fn validate_sources_and_results(
    pool: &MySqlPool,
    ctx: &AccessContext,
    cid: &str,
    message_id: &str,
    input: &Value,
    checked_text: &mut super::context_authority::CheckedTextResults,
) -> Result<(Value, BTreeMap<String, Value>)> {
    let mut tx = AppTx::begin(pool).await?;
    conversations::assert_readable_in_tx(&mut tx, ctx, cid).await?;
    let prepared = prepare_sources_in_tx(&mut tx, ctx, cid, message_id, input).await?;
    tx.commit().await?;
    finish_validate_sources(pool, ctx, input, prepared, checked_text).await
}

pub(super) async fn prepare_sources_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    cid: &str,
    message_id: &str,
    input: &Value,
) -> Result<PreparedEvidenceSources> {
    contracts::validate("SaveAnalysisEvidenceInput", input)?;
    if serde_json::to_vec(input)
        .map_err(|_| Error::new("invalid_input"))?
        .len()
        > 128 * 1024
    {
        return Err(Error::new("request_too_large"));
    }
    let mut references = BTreeMap::<String, Value>::new();
    let conditions = analysis::read_evidence_conditions_in_tx(
        tx,
        ctx,
        cid,
        input["task_id"]
            .as_str()
            .ok_or(crate::types::Error::new("invalid_input"))?,
        epoch(
            input["condition_version"]
                .as_str()
                .ok_or(crate::types::Error::new("invalid_input"))?,
        )?,
    )
    .await?;
    super::knowledge::check_adoptable_refs_in_tx(tx, ctx, &conditions["knowledge_refs"]).await?;
    let mut knowledge_refs = conditions["knowledge_refs"]
        .as_array()
        .ok_or(crate::types::Error::new("invalid_input"))?
        .clone();
    for finding in input["findings"]
        .as_array()
        .ok_or(crate::types::Error::new("invalid_input"))?
    {
        for reference in finding["query_refs"]
            .as_array()
            .ok_or(crate::types::Error::new("invalid_input"))?
        {
            let qid = reference["query_id"]
                .as_str()
                .ok_or(crate::types::Error::new("invalid_input"))?;
            if let Some(previous) = references.get(qid)
                && previous["result_ref"] != reference["result_ref"]
            {
                return Err(Error::new("invalid_evidence"));
            }
            references.insert(qid.to_owned(), reference.clone());
        }
        for reference in finding["knowledge_refs"]
            .as_array()
            .ok_or(crate::types::Error::new("invalid_input"))?
        {
            if !knowledge_refs.contains(reference) {
                knowledge_refs.push(reference.clone());
            }
        }
        if finding["query_refs"]
            .as_array()
            .ok_or(crate::types::Error::new("invalid_input"))?
            .is_empty()
            && finding["knowledge_refs"]
                .as_array()
                .ok_or(crate::types::Error::new("invalid_input"))?
                .is_empty()
        {
            return Err(Error::new("invalid_evidence"));
        }
    }
    let qids: Vec<String> = references.keys().cloned().collect();
    let loaded_with_confirm = queries::read_map_with_confirmation_in_tx(tx, ctx, &qids).await?;
    let mut loaded = HashMap::with_capacity(loaded_with_confirm.len());
    let mut all_query_refs = Vec::new();
    let mut seen_refs = HashSet::new();
    let mut snapshot_by_fp: HashMap<String, Value> = HashMap::new();
    let mut snapshots: HashMap<String, Value> = HashMap::new();
    for (qid, reference) in &references {
        let (query, confirmation_message_id) = loaded_with_confirm
            .get(qid)
            .ok_or(Error::new("not_available"))?;
        assert_query(query, cid, input, reference)?;
        if confirmation_message_id.as_deref() == Some(message_id) {
            return Err(Error::new("invalid_evidence"));
        }
        let refs = &query["knowledge_refs"];
        if let Some(items) = refs.as_array().filter(|items| !items.is_empty()) {
            for r in items {
                if seen_refs.insert(fingerprint(r)) {
                    all_query_refs.push(r.clone());
                }
            }
            let fp = fingerprint(refs);
            let snapshot = if let Some(cached) = snapshot_by_fp.get(&fp) {
                cached.clone()
            } else {
                let s = knowledge::semantic_snapshot_in_tx(tx, ctx, refs).await?;
                snapshot_by_fp.insert(fp, s.clone());
                s
            };
            snapshots.insert(qid.clone(), snapshot);
        }
        loaded.insert(qid.clone(), query.clone());
    }
    if !all_query_refs.is_empty() {
        super::knowledge::check_refs_in_tx(tx, ctx, &Value::Array(all_query_refs)).await?;
    }
    Ok(PreparedEvidenceSources {
        references,
        knowledge_refs,
        loaded,
        snapshots,
    })
}

pub(super) async fn finish_validate_sources(
    pool: &MySqlPool,
    ctx: &AccessContext,
    input: &Value,
    prepared: PreparedEvidenceSources,
    checked_text: &mut super::context_authority::CheckedTextResults,
) -> Result<(Value, BTreeMap<String, Value>)> {
    let PreparedEvidenceSources {
        references,
        knowledge_refs,
        loaded,
        snapshots,
    } = prepared;

    // 保存范围与查询实际任务一致；并发重叠平台权限与已保存结果读取，最终仍以权限回执为先决裁决。
    let pairs: Vec<(String, String)> = references
        .iter()
        .map(|(qid, reference)| {
            Ok((
                qid.clone(),
                reference["result_ref"]
                    .as_str()
                    .ok_or(Error::new("invalid_input"))?
                    .to_owned(),
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    let fetch_all = async {
        let mut fetched_map = BTreeMap::new();
        if pairs.len() == 1 {
            let qid = &pairs[0].0;
            let result = super::query_workflow::fetch_saved_results_for_query(
                pool,
                ctx,
                &loaded[qid],
                snapshots.get(qid),
                true,
            )
            .await;
            fetched_map.insert(qid.clone(), result);
        } else if pairs.len() > 1 {
            let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(8));
            let mut set = tokio::task::JoinSet::new();
            for (qid, _) in &pairs {
                let qid = qid.clone();
                let query = loaded[&qid].clone();
                let snapshot = snapshots.get(&qid).cloned();
                let pool = pool.clone();
                let ctx = ctx.clone();
                let semaphore = semaphore.clone();
                set.spawn(async move {
                    let _permit = semaphore.acquire_owned().await;
                    let fetched = super::query_workflow::fetch_saved_results_for_query(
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
                if let Ok((qid, fetched)) = joined {
                    fetched_map.insert(qid, fetched);
                }
            }
        }
        fetched_map
    };
    let (verdicts, mut fetched_results) = tokio::join!(
        super::context_authority::check_platform_authorities(&ctx.user_id, &pairs),
        fetch_all
    );
    for (qid, result_ref) in &pairs {
        match verdicts.get(&(qid.clone(), result_ref.clone())) {
            Some(Ok(())) => checked_text.record_result(qid, result_ref),
            Some(Err(error)) => return Err(Error::new(error.code)),
            None => return Err(Error::new("unavailable")),
        }
    }
    let mut results = BTreeMap::new();
    for (qid, _) in &pairs {
        let fetched = fetched_results
            .remove(qid)
            .ok_or(Error::new("unavailable"))??;
        results.insert(qid.clone(), fetched);
    }
    let mut query_coverage = Vec::with_capacity(references.len());
    for (qid, reference) in &references {
        let result = results.get(qid).ok_or(Error::new("result_unavailable"))?;
        if result["result_ref"] != reference["result_ref"] {
            return Err(Error::new("invalid_evidence"));
        }
        query_coverage.push(json!({"query_id":qid,"result_ref":result["result_ref"],
            "saved_row_count":result["saved_row_count"],"saved_result_complete":result["saved_result_complete"],
            "result_complete":result["result_complete"],"received_rows":result["rows"].as_array().ok_or(Error::new("result_unavailable"))?.len()}));
    }
    for finding in input["findings"]
        .as_array()
        .ok_or(crate::types::Error::new("invalid_input"))?
    {
        validate_finding(finding, &results)?;
    }
    let sources = json!({"result_dependencies":references.iter().map(|(qid,r)|json!({"query_id":qid,"result_ref":r["result_ref"]})).collect::<Vec<_>>(),
        "query_coverage":query_coverage,"knowledge_refs":knowledge_refs});
    contracts::validate("AnalysisEvidenceSources", &sources)?;
    Ok((sources, results))
}

pub(super) fn assert_query(
    query: &Value,
    cid: &str,
    input: &Value,
    reference: &Value,
) -> Result<()> {
    if query["conversation_id"] != cid
        || query["task_id"] != input["task_id"]
        || query["condition_version"] != input["condition_version"]
        || query["execution_state"] != "succeeded"
        || query["result_ref"] != reference["result_ref"]
    {
        return Err(Error::new("invalid_evidence"));
    }
    Ok(())
}

fn json_value_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn evidence_hint_error(hint: impl Into<String>) -> Error {
    Error::new("invalid_evidence").with_details(json!({ "hint": hint.into() }))
}

fn validate_finding(finding: &Value, results: &BTreeMap<String, Value>) -> Result<()> {
    for reference in finding["query_refs"]
        .as_array()
        .ok_or(crate::types::Error::new("invalid_input"))?
    {
        let result = results
            .get(
                reference["query_id"]
                    .as_str()
                    .ok_or(crate::types::Error::new("invalid_input"))?,
            )
            .ok_or_else(|| {
                evidence_hint_error("本次save_analysis_evidence未生效：query_refs引用的query_id不在有效已核查询结果中。")
            })?;
        for column in reference["columns"]
            .as_array()
            .ok_or(crate::types::Error::new("invalid_input"))?
        {
            if result["columns"]
                .as_array()
                .ok_or(Error::new("result_unavailable"))?
                .iter()
                .filter(|c| c["name"] == *column)
                .count()
                != 1
            {
                return Err(evidence_hint_error(format!(
                    "本次save_analysis_evidence未生效：query_refs.columns中的列名 {} 在查询结果columns中不存在或存在重名。",
                    column
                )));
            }
        }
        if (result["result_complete"] != true
            || result["rows"].as_array().is_none_or(Vec::is_empty))
            && finding["limitations"]
                .as_array()
                .ok_or(crate::types::Error::new("invalid_input"))?
                .is_empty()
        {
            return Err(evidence_hint_error(
                "本次save_analysis_evidence未生效：查询结果为空行或部分结果（result_complete!=true）时，同条finding的limitations不能为空数组。",
            ));
        }
    }
    for figure in finding["figures"]
        .as_array()
        .ok_or(crate::types::Error::new("invalid_input"))?
    {
        let fig_qid = figure["query_id"].as_str().unwrap_or("");
        let fig_col = figure["column"].as_str().unwrap_or("");
        let reference = finding["query_refs"]
            .as_array()
            .ok_or(crate::types::Error::new("invalid_input"))?
            .iter()
            .find(|r| {
                r["query_id"] == figure["query_id"]
                    && r["columns"]
                        .as_array()
                        .is_some_and(|columns| columns.contains(&figure["column"]))
            })
            .ok_or_else(|| {
                evidence_hint_error(format!(
                    "本次save_analysis_evidence未生效：figures引用的列 '{}'（query_id={}）未包含在同一条finding对应query_id的query_refs.columns列表中；请把figures用到的全部列名补齐到本条finding的query_refs.columns后重试。",
                    fig_col, fig_qid
                ))
            })?;
        let result = &results[reference["query_id"]
            .as_str()
            .ok_or(crate::types::Error::new("invalid_input"))?];
        let column = result["columns"]
            .as_array()
            .ok_or(Error::new("result_unavailable"))?
            .iter()
            .position(|c| c["name"] == figure["column"])
            .ok_or_else(|| {
                evidence_hint_error(format!(
                    "本次save_analysis_evidence未生效：figures引用的列 '{}' 不在查询结果columns中。",
                    fig_col
                ))
            })?;
        let row_idx = figure["row_index"]
            .as_u64()
            .ok_or(crate::types::Error::new("invalid_input"))? as usize;
        let value = result["rows"]
            .as_array()
            .ok_or(Error::new("result_unavailable"))?
            .get(row_idx)
            .and_then(|row| row.as_array())
            .and_then(|row| row.get(column))
            .ok_or_else(|| {
                evidence_hint_error(format!(
                    "本次save_analysis_evidence未生效：figures引用的 row_index={} 超出查询已保存结果行数范围。",
                    row_idx
                ))
            })?;
        // 原始单元格JSON类型与内容严格逐字核对，不经浮点近似或字符串/数值强转。
        if value != &figure["value"] {
            return Err(evidence_hint_error(format!(
                "本次save_analysis_evidence未生效：figures中列 '{}'（row_index={}）的value与get_query返回的results.rows原始单元格不一致（结果原值JSON类型为{}，本次提交为{}）。请直接原样复制results.rows对应单元格的JSON值与类型（如decimal_string列保持原精确string，原生number/boolean/null保持原JSON类型），切勿做字符串与数值互转或舍入。",
                fig_col,
                row_idx,
                json_value_kind(value),
                json_value_kind(&figure["value"])
            )));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn save_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    conv: &crate::modules::conversations::LockedConversation,
    run: &mut crate::modules::runtime::LockedRun,
    operation: &str,
    input: &Value,
    sources: &Value,
    checked_text: &super::context_authority::CheckedTextResults,
) -> Result<(Value, bool)> {
    let cid = conv.id.as_str();
    let message_id = run.message_id.clone();
    let tasks = analysis::lock_tasks_in_tx(tx, cid).await?;
    let conditions = analysis::read_evidence_conditions_in_tx(
        tx,
        ctx,
        cid,
        input["task_id"]
            .as_str()
            .ok_or(Error::new("invalid_input"))?,
        epoch(
            input["condition_version"]
                .as_str()
                .ok_or(Error::new("invalid_input"))?,
        )?,
    )
    .await?;
    let deps = sources["result_dependencies"]
        .as_array()
        .ok_or(Error::new("invalid_evidence"))?;
    let qids: Vec<String> = deps
        .iter()
        .map(|r| {
            r["query_id"]
                .as_str()
                .map(str::to_owned)
                .ok_or(Error::new("invalid_evidence"))
        })
        .collect::<Result<Vec<_>>>()?;
    let loaded = queries::read_map_with_confirmation_in_tx(tx, ctx, &qids).await?;
    let mut merged_authority = super::context_authority::from_sources(sources)?;
    let mut all_query_refs = Vec::new();
    let mut seen_refs = HashSet::new();
    for reference in deps {
        let qid = reference["query_id"]
            .as_str()
            .ok_or(Error::new("invalid_evidence"))?;
        let (query, confirmation_message_id) =
            loaded.get(qid).ok_or(Error::new("not_available"))?;
        assert_query(query, cid, input, reference)?;
        if confirmation_message_id.as_deref() == Some(message_id.as_str()) {
            return Err(Error::new("invalid_evidence"));
        }
        if !checked_text.allows_query(qid) {
            return Err(Error::new("stale_context"));
        }
        let query_authority = super::context_authority::from_sources(query)?;
        if !checked_text.allows(&query_authority, false) {
            return Err(Error::new("stale_context"));
        }
        for r in query["knowledge_refs"]
            .as_array()
            .ok_or(Error::new("invalid_input"))?
        {
            if seen_refs.insert(fingerprint(r)) {
                all_query_refs.push(r.clone());
            }
        }
        // 引用成功结果也继承生成该查询时的来源，不能只留下结果自身的可读权限。
        super::context_authority::merge(&mut merged_authority, &query_authority)?;
    }
    if !all_query_refs.is_empty() {
        super::knowledge::check_refs_in_tx(tx, ctx, &Value::Array(all_query_refs))
            .await
            .map_err(|error| match error.code {
                "not_available" => Error::new("stale_context"),
                _ => error,
            })?;
    }
    // 合并条件引用与来源引用去重单批核验，消除条件引用被重复遍历两次。
    let mut adopt_refs = Vec::new();
    let mut seen_adopt = HashSet::new();
    for list in [&conditions["knowledge_refs"], &sources["knowledge_refs"]] {
        for r in list.as_array().ok_or(Error::new("invalid_input"))? {
            if seen_adopt.insert(fingerprint(r)) {
                adopt_refs.push(r.clone());
            }
        }
    }
    super::knowledge::check_adoptable_refs_in_tx(tx, ctx, &Value::Array(adopt_refs)).await?;
    let dirty = super::context_authority::merge_run_snapshot(run, &merged_authority)?;
    let receipt = analysis::save_evidence_in_tx(
        tx,
        &tasks,
        ctx,
        operation,
        &message_id,
        input,
        analysis::EvidenceSaveSources {
            references: sources,
        },
    )
    .await?;
    Ok((receipt, dirty))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn figures_preserve_exact_decimal_and_must_be_in_the_finding_references() {
        let result = json!({"columns":[{"name":"amount"}],"rows":[["9007199254740993.01"]],"result_complete":true});
        let results = BTreeMap::from([("q".into(), result)]);
        let mut finding = json!({"query_refs":[{"query_id":"q","columns":["amount"]}],"limitations":[],"figures":[{"query_id":"q","column":"amount","row_index":0,"value":"9007199254740993.01"}]});
        assert!(validate_finding(&finding, &results).is_ok());
        finding["figures"][0]["value"] = json!(9007199254740992.0);
        assert_eq!(
            validate_finding(&finding, &results).unwrap_err().code,
            "invalid_evidence"
        );
        finding["figures"][0]["value"] = json!("9007199254740993.01");
        finding["query_refs"] = json!([]);
        assert_eq!(
            validate_finding(&finding, &results).unwrap_err().code,
            "invalid_evidence"
        );
    }
    #[test]
    fn partial_or_empty_results_require_an_explicit_limitation() {
        for result in [
            json!({"columns":[{"name":"amount"}],"rows":[],"result_complete":true}),
            json!({"columns":[{"name":"amount"}],"rows":[["1"]],"result_complete":false}),
        ] {
            let results = BTreeMap::from([("q".into(), result)]);
            let mut finding = json!({"query_refs":[{"query_id":"q","columns":["amount"]}],"limitations":[],"figures":[]});
            assert_eq!(
                validate_finding(&finding, &results).unwrap_err().code,
                "invalid_evidence"
            );
            finding["limitations"] = json!(["只覆盖已返回范围"]);
            assert!(validate_finding(&finding, &results).is_ok());
        }
    }

    #[test]
    fn ambiguous_column_names_need_explicit_sql_aliases() {
        let result = json!({"columns":[{"name":"amount"},{"name":"amount"}],"rows":[["1","2"]],"result_complete":true});
        let results = BTreeMap::from([("q".into(), result)]);
        let finding = json!({"query_refs":[{"query_id":"q","columns":["amount"]}],"limitations":[],"figures":[]});
        assert_eq!(
            validate_finding(&finding, &results).unwrap_err().code,
            "invalid_evidence"
        );
    }

    #[test]
    fn native_sqlite_numeric_cells_reject_stringified_figures_and_missing_query_ref_columns() {
        let result = json!({
            "columns": [
                {"name": "build_id"},
                {"name": "observed_days"},
                {"name": "task_completion_rate"}
            ],
            "rows": [
                ["SB2", 30, 0.44221105527638194],
                ["SB3", 7, 0.4166666666666667],
                ["SB4", 0, null]
            ],
            "result_complete": true
        });
        let results = BTreeMap::from([("q_voice".into(), result)]);
        let missing_col_finding = json!({
            "query_refs": [{"query_id": "q_voice", "columns": ["build_id", "task_completion_rate"]}],
            "limitations": [],
            "figures": [
                {"query_id": "q_voice", "column": "observed_days", "row_index": 0, "value": 30}
            ]
        });
        let missing_err = validate_finding(&missing_col_finding, &results).unwrap_err();
        assert_eq!(missing_err.code, "invalid_evidence");
        assert!(
            missing_err.details.unwrap()["hint"]
                .as_str()
                .unwrap()
                .contains("observed_days")
        );

        let stringified_finding = json!({
            "query_refs": [{"query_id": "q_voice", "columns": ["build_id", "observed_days", "task_completion_rate"]}],
            "limitations": [],
            "figures": [
                {"query_id": "q_voice", "column": "observed_days", "row_index": 1, "value": "7"}
            ]
        });
        let type_err = validate_finding(&stringified_finding, &results).unwrap_err();
        assert_eq!(type_err.code, "invalid_evidence");
        let type_hint = type_err.details.unwrap()["hint"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(type_hint.contains("number") && type_hint.contains("string"));

        let native_finding = json!({
            "query_refs": [{"query_id": "q_voice", "columns": ["build_id", "observed_days", "task_completion_rate"]}],
            "limitations": [],
            "figures": [
                {"query_id": "q_voice", "column": "observed_days", "row_index": 1, "value": 7},
                {"query_id": "q_voice", "column": "task_completion_rate", "row_index": 1, "value": 0.4166666666666667},
                {"query_id": "q_voice", "column": "task_completion_rate", "row_index": 2, "value": null}
            ]
        });
        assert!(validate_finding(&native_finding, &results).is_ok());
    }
}
