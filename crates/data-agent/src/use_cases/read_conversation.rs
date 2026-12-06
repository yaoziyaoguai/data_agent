use crate::{
    contracts::generated::{LoadedOutputRange, RunStepList, RunStepSummary},
    modules::{analysis, conversations, knowledge, runtime},
    persistence::AppTx,
    types::{AccessContext, Error, Result, epoch, fingerprint},
};
use serde_json::{Value, json};
use sqlx::MySqlPool;
use std::collections::{BTreeSet, HashMap, HashSet};

use super::context_authority::{self, AuthorityUse, CheckedTextResults};

// 运行活动中文提示：与use_cases::data_tools收录的工具名一一映射；未知工具不猜文案。
fn activity_label(tool: &str) -> Option<&'static str> {
    Some(match tool {
        "search_knowledge" => "正在检索语义知识",
        "read_knowledge" => "正在阅读知识对象",
        "read_source" => "正在读取来源原文",
        "read" => "正在读取技能文件",
        "validate_sql" => "正在核验SQL",
        "request_query" => "正在起草数据查询",
        "execute_query" => "正在执行数据查询",
        "get_query" => "正在核对查询状态",
        "cancel_query" => "正在取消查询",
        "update_analysis_task" => "正在整理分析任务",
        "save_analysis_evidence" => "正在保存分析依据",
        "prepare_analysis_answer" => "正在准备回答",
        "present_analysis_answer" => "正在生成回答",
        "save_analysis_report" => "正在保存分析报告",
        "read_analysis_report" => "正在读取分析报告",
        "prepare_skill_draft" => "正在准备技能草稿",
        "manage_personal_asset" => "正在整理个人资产",
        "propose_semantic_change" => "正在提交语义修订",
        "read_conversation" => "正在读取会话记录",
        "read_analysis_task" => "正在读取分析任务",
        _ => return None,
    })
}

async fn read_output_history(
    tx: &mut AppTx<'_>,
    cid: &str,
    events: &[Value],
    loaded: Option<&[LoadedOutputRange]>,
) -> Result<Vec<runtime::OutputHistory>> {
    let attempts = events
        .iter()
        .filter_map(|event| event["payload"]["attempt_id"].as_str().map(str::to_owned))
        .chain(
            loaded
                .into_iter()
                .flatten()
                .map(|range| range.attempt_id.clone()),
        )
        .collect::<HashSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    runtime::read_output_history_in_tx(tx, cid, &attempts).await
}

fn bind_result_dependencies(output: &mut runtime::OutputHistory) {
    context_authority::exclude_skill_previews(&mut output.delta_authority);
    if let Ok(units) = &mut output.units {
        for unit in units {
            let mut authority = context_authority::empty();
            authority["query_results"] = json!(unit.result_dependencies);
            let merged = unit
                .authorities
                .iter()
                .try_for_each(|source| context_authority::merge(&mut authority, source));
            unit.authorities = vec![match merged {
                Ok(()) => authority,
                Err(_) => Value::Null,
            }];
        }
    }
}

async fn history_readable_cached(
    tx: &mut AppTx<'_>,
    context: &AccessContext,
    checked: &CheckedTextResults,
    authority: &Value,
    cache: &mut HashMap<String, bool>,
) -> Result<bool> {
    if !checked.allows(authority, true) {
        return Ok(false);
    }
    if !context_authority::has_sources(authority) {
        return Ok(true);
    }
    // query_results 已由上方 checked.allows(authority, true) 核验，按其余来源指纹去重避免重复查知识依赖。
    let non_result = [
        &authority["knowledge"],
        &authority["knowledge_entries"],
        &authority["sources"],
        &authority["memories"],
        &authority["skills"],
        &authority["source_skills"],
        &authority["historical_analyses"],
    ];
    if non_result
        .iter()
        .all(|v| v.as_array().is_none_or(Vec::is_empty))
    {
        return Ok(true);
    }
    let key = fingerprint(&json!(non_result));
    if let Some(&cached) = cache.get(&key) {
        return Ok(cached);
    }
    let readable =
        match context_authority::validate_in_tx(tx, context, authority, AuthorityUse::Historical)
            .await
        {
            Ok(_) => true,
            Err(error)
                if super::personal_assets::unavailable_text(&error)
                    || matches!(error.code, "invalid_evidence" | "stale_source") =>
            {
                false
            }
            Err(error) => return Err(error),
        };
    cache.insert(key, readable);
    Ok(readable)
}

fn delta_seqs_by_attempt(events: &[Value]) -> Result<HashMap<String, Vec<u64>>> {
    let mut map: HashMap<String, Vec<u64>> = HashMap::new();
    for event in events {
        if event["type"].as_str() == Some("assistant_delta")
            && let Some(attempt) = event["payload"]["attempt_id"].as_str()
        {
            let seq = epoch(
                event["payload"]["chunk_seq"]
                    .as_str()
                    .ok_or(Error::new("invalid_input"))?,
            )?;
            map.entry(attempt.to_owned()).or_default().push(seq);
        }
    }
    Ok(map)
}

fn output_has_uncovered_delta(
    output: &runtime::OutputHistory,
    deltas: &HashMap<String, Vec<u64>>,
) -> bool {
    let Some(seqs) = deltas.get(&output.attempt_id) else {
        return false;
    };
    if output.state != "committed" {
        return true;
    }
    let Ok(units) = &output.units else {
        return true;
    };
    seqs.iter().any(|&seq| {
        !units.iter().any(|unit| {
            unit.chunk_range.as_ref().is_some_and(|range| {
                range.attempt_id == output.attempt_id && (range.first..=range.last).contains(&seq)
            })
        })
    })
}

fn collect_output_result_keys(
    outputs: &[runtime::OutputHistory],
    deltas: &HashMap<String, Vec<u64>>,
) -> Result<Vec<context_authority::ResultKey>> {
    let mut keys = BTreeSet::new();
    for output in outputs {
        for unit in output.units.iter().flatten() {
            for authority in &unit.authorities {
                if context_authority::has_sources(authority) {
                    keys.extend(context_authority::result_keys(authority, true)?);
                }
            }
        }
        if output_has_uncovered_delta(output, deltas)
            && context_authority::has_sources(&output.delta_authority)
        {
            keys.extend(context_authority::result_keys(
                &output.delta_authority,
                true,
            )?);
        }
    }
    Ok(keys.into_iter().collect())
}

async fn apply_output_projections_in_tx(
    tx: &mut AppTx<'_>,
    context: &AccessContext,
    cid: &str,
    outputs: Vec<runtime::OutputHistory>,
    checked: &CheckedTextResults,
    deltas: &HashMap<String, Vec<u64>>,
    events: &mut [Value],
) -> Result<HashMap<String, String>> {
    const RESTRICTED: &str = "部分内容因来源不可读而隐藏。";
    let active: Vec<String> = outputs
        .iter()
        .filter(|output| output.state != "committed")
        .map(|output| output.attempt_id.clone())
        .collect();
    let mut current = if active.is_empty() {
        HashMap::new()
    } else {
        runtime::read_output_history_in_tx(tx, cid, &active)
            .await?
            .into_iter()
            .map(|output| (output.attempt_id.clone(), output))
            .collect::<HashMap<_, _>>()
    };
    let mut cache = HashMap::new();
    let mut projections = HashMap::with_capacity(outputs.len());
    for mut output in outputs {
        if output.state != "committed" {
            output = current
                .remove(&output.attempt_id)
                .ok_or(Error::new("not_available"))?;
            bind_result_dependencies(&mut output);
        }
        let needs_delta = output_has_uncovered_delta(&output, deltas);
        let mut displayed = Vec::new();
        let mut chunks = Vec::new();
        let mut all_readable = output.units.is_ok();
        if let Ok(units) = output.units {
            for unit in units {
                let readable =
                    history_readable_cached(tx, context, checked, &unit.authorities[0], &mut cache)
                        .await?;
                all_readable &= readable;
                displayed.push(if readable {
                    unit.text
                } else {
                    RESTRICTED.to_owned()
                });
                if let Some(range) = unit.chunk_range {
                    chunks.push((range, readable));
                }
            }
        }
        let delta_readable = needs_delta
            && output.state != "superseded"
            && all_readable
            && history_readable_cached(tx, context, checked, &output.delta_authority, &mut cache)
                .await?;
        let body = if displayed.is_empty() {
            RESTRICTED.to_owned()
        } else {
            displayed.join(runtime::ANSWER_SEPARATOR)
        };
        projections.insert(
            output.attempt_id,
            (output.state, body, chunks, delta_readable),
        );
    }
    for event in events {
        let Some(attempt) = event["payload"]["attempt_id"].as_str() else {
            continue;
        };
        let Some((state, body, chunks, delta_readable)) = projections.get(attempt) else {
            continue;
        };
        let kind = event["type"].as_str();
        if kind == Some("assistant_delta") {
            let sequence = epoch(
                event["payload"]["chunk_seq"]
                    .as_str()
                    .ok_or(Error::new("invalid_input"))?,
            )?;
            let readable = chunks
                .iter()
                .find(|(range, _)| {
                    range.attempt_id == attempt && (range.first..=range.last).contains(&sequence)
                })
                .map_or(*delta_readable, |(_, readable)| *readable);
            if !readable {
                event["payload"]["text"] = json!(RESTRICTED);
            }
        } else if kind == Some("assistant_committed") {
            event["payload"]["text"] = json!(body);
        }
        event["payload"]["projection_state"] = json!(state);
    }
    Ok(projections
        .into_iter()
        .map(|(attempt, (state, ..))| (attempt, state))
        .collect())
}

// 快照与 SSE 重放只投影原提交的来源边界；无平台结果依赖时在首事务内单次完成。
async fn project_output_history_from_tx(
    pool: &MySqlPool,
    mut tx: AppTx<'_>,
    context: &AccessContext,
    cid: &str,
    mut outputs: Vec<runtime::OutputHistory>,
    events: &mut [Value],
) -> Result<HashMap<String, String>> {
    if outputs.is_empty() {
        tx.commit().await?;
        return Ok(HashMap::new());
    }
    for output in &mut outputs {
        bind_result_dependencies(output);
    }
    let deltas = delta_seqs_by_attempt(events)?;
    let keys = collect_output_result_keys(&outputs, &deltas)?;
    if keys.is_empty() && outputs.iter().all(|output| output.state == "committed") {
        let states = apply_output_projections_in_tx(
            &mut tx,
            context,
            cid,
            outputs,
            &CheckedTextResults::default(),
            &deltas,
            events,
        )
        .await?;
        tx.commit().await?;
        return Ok(states);
    }
    let local = super::query_workflow::check_local_result_authorities_with_known_cid_in_tx(
        &mut tx,
        context,
        &keys,
        Some(cid),
    )
    .await?;
    tx.commit().await?;
    let mut checked = CheckedTextResults::default();
    checked.finish_with_local(context, local, true).await?;

    let mut tx = AppTx::begin(pool).await?;
    conversations::assert_readable_in_tx(&mut tx, context, cid).await?;
    let states =
        apply_output_projections_in_tx(&mut tx, context, cid, outputs, &checked, &deltas, events)
            .await?;
    tx.commit().await?;
    Ok(states)
}

pub async fn list_history(
    pool: &MySqlPool,
    context: &AccessContext,
    before: Option<&str>,
    query: &str,
) -> Result<crate::contracts::generated::History> {
    let mut tx = AppTx::begin(pool).await?;
    let result = conversations::list_conversations_in_tx(&mut tx, context, before, query).await?;
    tx.commit().await?;
    Ok(result)
}
pub async fn read_events(
    pool: &MySqlPool,
    context: &AccessContext,
    cid: &str,
    after: u64,
) -> Result<Vec<Value>> {
    read_events_with_context(pool, context, cid, after, false).await
}

pub async fn read_events_with_context(
    pool: &MySqlPool,
    context: &AccessContext,
    cid: &str,
    after: u64,
    has_catalog: bool,
) -> Result<Vec<Value>> {
    let mut tx = AppTx::begin(pool).await?;
    let mut events = conversations::read_events_in_tx(&mut tx, context, cid, after).await?;
    let outputs = read_output_history(&mut tx, cid, &events, None).await?;
    if outputs.is_empty() {
        tx.commit().await?;
        return Ok(events);
    }
    if has_catalog {
        project_output_history_from_tx(pool, tx, context, cid, outputs, &mut events).await?;
        return Ok(events);
    }
    tx.commit().await?;
    let context = super::knowledge::catalog_context(context).await?;
    let tx = AppTx::begin(pool).await?;
    project_output_history_from_tx(pool, tx, &context, cid, outputs, &mut events).await?;
    Ok(events)
}

pub async fn live_states(
    pool: &MySqlPool,
    context: &AccessContext,
    cid: &str,
    include_tasks: bool,
) -> Result<Value> {
    let mut tx = AppTx::begin(pool).await?;
    conversations::assert_readable_in_tx(&mut tx, context, cid).await?;
    let mut state = json!({"runs":run_states_in_tx(&mut tx, context, cid).await?});
    if include_tasks {
        state["tasks"] = json!(task_states_in_tx(&mut tx, cid).await?);
    }
    tx.commit().await?;
    Ok(state)
}

async fn task_states_in_tx(tx: &mut AppTx<'_>, cid: &str) -> Result<Vec<Value>> {
    let mut tasks = analysis::read_tasks_in_tx(tx, cid).await?;
    // §5：报告卡首次保存事件序号作为展示锚点；同一读取事务内组合，覆盖Snapshot与refresh同一路径。
    // 无保存事件的旧记录省略可选字段，不填0或null冒充锚点。
    let report_ids: Vec<String> = tasks
        .iter()
        .filter_map(|task| task["report_ref"]["report_id"].as_str().map(str::to_owned))
        .collect();
    if !report_ids.is_empty() {
        let anchors = conversations::report_first_saved_seq_in_tx(tx, cid, &report_ids).await?;
        for task in &mut tasks {
            if let Some(report_id) = task["report_ref"]["report_id"].as_str()
                && let Some(seq) = anchors.get(report_id)
            {
                task["report_timeline_event_seq"] = json!(seq);
            }
        }
    }
    Ok(tasks)
}

fn decorate_runs(
    runs: &mut [Value],
    result_queries: &HashMap<String, String>,
    activity: &HashMap<String, runtime::ToolActivity>,
    names: &HashMap<String, String>,
) -> Result<()> {
    for run in runs {
        let result_query_id = run["message_id"]
            .as_str()
            .and_then(|message| result_queries.get(message));
        run["purpose"] = if result_query_id.is_some() {
            json!("query_result")
        } else {
            json!("user_request")
        };
        run["result_query_id"] = result_query_id.map(|qid| json!(qid)).unwrap_or(Value::Null);
        // 运行中才提示活动；最近一次登记的工具名映射为中文动作，未知工具不编造文案。
        if run["state"] == "running"
            && let Some(activity) =
                activity.get(run["run_id"].as_str().ok_or(Error::new("invalid_input"))?)
        {
            if let Some(label) = activity_label(&activity.tool) {
                run["activity_label"] = json!(label);
            }
            run["completed_steps"] = json!(activity.completed);
            run["completed_step_summaries"] = json!(step_summaries(activity, names));
        }
    }
    Ok(())
}

async fn run_states_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    cid: &str,
) -> Result<Vec<Value>> {
    // run身份由runtime提供，结果通知关联由conversations可信记录组合；不跨模块私表SQL。
    let mut runs = runtime::read_runs_in_tx(tx, cid).await?;
    if runs.is_empty() {
        return Ok(runs);
    }
    let result_queries = conversations::result_query_map_in_tx(tx, cid).await?;
    let has_running = runs.iter().any(|run| run["state"] == "running");
    let (activity, names) = if has_running {
        let activity = runtime::tool_activity_in_tx(tx, cid, None).await?;
        let names = step_names(tx, ctx, activity.values()).await?;
        (activity, names)
    } else {
        (HashMap::new(), HashMap::new())
    };
    decorate_runs(&mut runs, &result_queries, &activity, &names)?;
    Ok(runs)
}

fn activity_targets<'a>(
    activities: impl Iterator<Item = &'a runtime::ToolActivity>,
) -> HashSet<String> {
    activities
        .flat_map(|activity| {
            activity
                .steps
                .iter()
                .flat_map(|step| step.target_ids.iter().cloned())
        })
        .collect()
}

async fn step_names_for_targets(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    targets: HashSet<String>,
) -> Result<HashMap<String, String>> {
    if targets.is_empty() {
        return Ok(HashMap::new());
    }
    knowledge::candidate_meta_in_tx(tx, ctx, &targets.into_iter().collect::<Vec<_>>(), None)
        .await?
        .into_iter()
        .filter(|object| object["state"] == "enabled")
        .map(|object| {
            let id = object["id"].as_str().ok_or(Error::new("invalid_input"))?;
            let name = object["name"].as_str().ok_or(Error::new("invalid_input"))?;
            Ok((id.to_owned(), name.to_owned()))
        })
        .collect()
}

async fn step_names<'a>(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    activities: impl Iterator<Item = &'a runtime::ToolActivity>,
) -> Result<HashMap<String, String>> {
    step_names_for_targets(tx, ctx, activity_targets(activities)).await
}

fn step_summaries(
    activity: &runtime::ToolActivity,
    names: &HashMap<String, String>,
) -> Vec<RunStepSummary> {
    activity
        .steps
        .iter()
        .filter_map(|step| {
            let resolved: Vec<&str> = step
                .target_ids
                .iter()
                .filter_map(|id| names.get(id).map(String::as_str))
                .collect();
            Some(RunStepSummary {
                category: activity_label(&step.tool)?
                    .trim_start_matches("正在")
                    .to_owned(),
                target_name: (!resolved.is_empty()).then(|| resolved.join("、")),
                duration_ms: step.duration_ms,
            })
        })
        .collect()
}

pub async fn run_steps(
    pool: &MySqlPool,
    ctx: &AccessContext,
    cid: &str,
    run_id: &str,
) -> Result<RunStepList> {
    let mut tx = AppTx::begin(pool).await?;
    conversations::assert_readable_in_tx(&mut tx, ctx, cid).await?;
    let activities = runtime::tool_activity_in_tx(&mut tx, cid, Some(run_id)).await?;
    let steps = if let Some(activity) = activities.get(run_id) {
        let names = step_names(&mut tx, ctx, std::iter::once(activity)).await?;
        step_summaries(activity, &names)
    } else {
        Vec::new()
    };
    tx.commit().await?;
    Ok(RunStepList { steps })
}

pub async fn read_conversation(
    pool: &MySqlPool,
    context: &AccessContext,
    cid: &str,
) -> Result<Value> {
    read_page(pool, context, cid, None, None, None).await
}
pub async fn read_page(
    pool: &MySqlPool,
    context: &AccessContext,
    cid: &str,
    before: Option<u64>,
    after: Option<u64>,
    loaded: Option<&[LoadedOutputRange]>,
) -> Result<Value> {
    let mut tx = AppTx::begin(pool).await?;
    let last = conversations::read_conversation_head_in_tx(&mut tx, context, cid).await?;
    let mut events = conversations::event_page_readable_in_tx(&mut tx, cid, before, after).await?;
    let page_len = events.len();
    let mut loaded_counts = Vec::new();
    for range in loaded.into_iter().flatten() {
        let first = epoch(&range.first_event_seq)?;
        let last_seq = epoch(&range.last_event_seq)?;
        if first > last_seq {
            return Err(Error::new("invalid_input"));
        }
        let cached = conversations::output_event_range_readable_in_tx(
            &mut tx,
            cid,
            &range.attempt_id,
            first,
            last_seq,
        )
        .await?;
        loaded_counts.push((range, cached.len()));
        events.extend(cached);
    }
    let tasks = task_states_in_tx(&mut tx, cid).await?;
    let runs = run_states_in_tx(&mut tx, context, cid).await?;
    let outputs = read_output_history(&mut tx, cid, &events, loaded).await?;
    let states =
        project_output_history_from_tx(pool, tx, context, cid, outputs, &mut events).await?;
    let mut cached_events = events.split_off(page_len).into_iter();
    let mut output_projections = Vec::new();
    for (range, count) in loaded_counts {
        let current_events = cached_events.by_ref().take(count).collect::<Vec<_>>();
        let state = states.get(&range.attempt_id);
        let current_fingerprint = fingerprint(&json!({
            "conversation_id":cid,"attempt_id":range.attempt_id,
            "first_event_seq":range.first_event_seq,"last_event_seq":range.last_event_seq,
            "output_state":state,"events":current_events,
        }));
        let outcome = if state.is_none() {
            "not_available"
        } else if range.projection_fingerprint.as_deref() == Some(current_fingerprint.as_str()) {
            "unchanged"
        } else {
            "replace"
        };
        let mut projection = json!({
            "attempt_id":range.attempt_id,"first_event_seq":range.first_event_seq,
            "last_event_seq":range.last_event_seq,"output_state":state,
            "projection_fingerprint":current_fingerprint,"projection_result":outcome,
        });
        if outcome == "replace" {
            projection["events"] = json!(current_events);
        }
        output_projections.push(projection);
    }
    let hidden: HashSet<String> = events
        .iter()
        .filter(|e| e["type"] == "assistant_replaced")
        .filter_map(|e| {
            e["payload"]["replaces_attempt_id"]
                .as_str()
                .map(str::to_owned)
        })
        .collect();
    let mut messages = Vec::new();
    for event in &events {
        let payload = &event["payload"];
        if event["type"] == "message" {
            messages.push(
                json!({"event_seq":event["event_seq"],"role":"user","message_id":payload["message_id"],"text":payload["text"],"attempt_id":null,"committed":true}),
            );
        }
        if event["type"] == "assistant_committed" {
            messages.push(json!({"event_seq":event["event_seq"],"output_id":payload["output_id"],"role":"assistant","text":payload["text"],"attempt_id":payload["attempt_id"],"committed":true}));
        }
    }
    let mut committed: HashSet<String> = messages
        .iter()
        .filter_map(|m| m["attempt_id"].as_str().map(str::to_owned))
        .collect();
    committed.extend(
        states
            .iter()
            .filter(|(_, state)| state.as_str() == "committed")
            .map(|(id, _)| id.clone()),
    );
    let mut partials = std::collections::BTreeMap::<String, String>::new();
    for event in &events {
        if event["type"] == "assistant_delta" {
            let p = &event["payload"];
            if let Some(attempt) = p["attempt_id"].as_str()
                && !hidden.contains(attempt)
                && states
                    .get(attempt)
                    .is_none_or(|state| state != "superseded")
                && !committed.contains(attempt)
            {
                partials
                    .entry(attempt.to_owned())
                    .or_default()
                    .push_str(p["text"].as_str().unwrap_or(""));
            }
        }
    }
    for (attempt, text) in partials {
        messages
            .push(json!({"role":"assistant","text":text,"attempt_id":attempt,"committed":false}));
    }
    let mut snapshot = json!({"last_event_seq":events.last().map(|v|v["event_seq"].clone()).unwrap_or(json!(after.unwrap_or(0).to_string())),"has_newer":after.is_some() && events.last().and_then(|v|v["event_seq"].as_str()).and_then(|v|v.parse::<u64>().ok()).unwrap_or(after.unwrap_or(0))<last,"conversation_id":cid,"messages":messages,"tasks":tasks,"runs":runs,"events":events,"first_event_seq":events.first().map(|v|v["event_seq"].clone()).unwrap_or(json!("0")),"has_older":events.first().is_some_and(|v|v["event_seq"].as_str().and_then(|n|n.parse::<u64>().ok()).is_some_and(|n|n>1))});
    if loaded.is_some() {
        snapshot["output_projections"] = json!(output_projections);
    }
    Ok(snapshot)
}

#[cfg(test)]
mod tests {
    use super::activity_label;

    #[test]
    fn known_tools_map_to_activity_labels_and_unknown_stays_silent() {
        for tool in [
            "search_knowledge",
            "read_knowledge",
            "read_source",
            "read",
            "validate_sql",
            "request_query",
            "execute_query",
            "get_query",
            "cancel_query",
            "update_analysis_task",
            "save_analysis_evidence",
            "prepare_analysis_answer",
            "present_analysis_answer",
            "save_analysis_report",
            "read_analysis_report",
            "prepare_skill_draft",
            "manage_personal_asset",
            "propose_semantic_change",
            "read_conversation",
            "read_analysis_task",
        ] {
            let label = activity_label(tool).unwrap_or_else(|| panic!("{tool}缺少活动提示"));
            assert!(label.starts_with("正在"), "{tool}提示不是动作式中文");
        }
        assert_eq!(activity_label("unknown_tool"), None);
    }
}
