use crate::{
    contracts::generated::{
        AnswerPartReference, AppendOutput, AssistantOutputBinding, ControlDeliveryRef, FinishRun,
        RenderedAnswerBinding, StopReason,
    },
    modules::{analysis, conversations, jobs, queries, runtime},
    persistence::AppTx,
    types::{AccessContext, Error, Result, epoch, fingerprint, id},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::MySqlPool;
use std::collections::BTreeSet;

/// FinishRun 请求的轻量头结构：经 JSON Schema 全量校验后仅解出控制字段，
/// 跳过 50KB–500KB `checkpoint` 的重复结构化反序列化与回写克隆。
#[derive(Deserialize)]
pub struct FinishRunHeader {
    pub answer_parts: Option<Vec<AnswerPartReference>>,
    pub answer_sdk_tool_call_id: Option<String>,
    pub commit_id: String,
    pub control_delivery_ref: Option<ControlDeliveryRef>,
    pub final_start_chunk_seq: Option<String>,
    pub final_text: Option<String>,
    pub lease_epoch: String,
    pub output_binding: Option<AssistantOutputBinding>,
    pub rendered_answer_binding: Option<RenderedAnswerBinding>,
    pub run_id: String,
}

impl From<FinishRun> for FinishRunHeader {
    fn from(input: FinishRun) -> Self {
        Self {
            answer_parts: input.answer_parts,
            answer_sdk_tool_call_id: input.answer_sdk_tool_call_id,
            commit_id: input.commit_id,
            control_delivery_ref: input.control_delivery_ref,
            final_start_chunk_seq: input.final_start_chunk_seq,
            final_text: input.final_text,
            lease_epoch: input.lease_epoch,
            output_binding: input.output_binding,
            rendered_answer_binding: input.rendered_answer_binding,
            run_id: input.run_id,
        }
    }
}

fn normalize_finish_raw_for_fingerprint(raw: &mut Value) {
    // Checkpoint.authority_revision 是 schema 中唯一可空可选字段，typed FinishRun 序列化会省略 null。
    if let Some(cp) = raw.get_mut("checkpoint").and_then(Value::as_object_mut)
        && cp.get("authority_revision").is_some_and(Value::is_null)
    {
        cp.remove("authority_revision");
    }
}

#[derive(Clone)]
pub struct RunContext {
    pub context: AccessContext,
    pub conversation_id: String,
    pub message_id: String,
}

pub async fn run_context(pool: &MySqlPool, run_id: &str) -> Result<RunContext> {
    let (cid, message_id) = runtime::locate_run_binding(pool, run_id).await?;
    let (loc, request_id) =
        conversations::locate_conversation_request(pool, &cid, &message_id).await?;
    Ok(RunContext {
        context: AccessContext {
            user_id: loc.owner_id,
            space_id: loc.space_id,
            request_id,
            table_access: None,
        },
        conversation_id: cid,
        message_id,
    })
}

pub async fn context_for_run(pool: &MySqlPool, run_id: &str) -> Result<AccessContext> {
    Ok(run_context(pool, run_id).await?.context)
}

pub async fn defer_busy_delivery(
    pool: &MySqlPool,
    context: &AccessContext,
    run_id: &str,
    lease: u64,
) -> Result<()> {
    let cid = runtime::locate_run(pool, run_id).await?;
    let mut tx = AppTx::begin(pool).await?;
    let conversation = conversations::lock_conversation_in_tx(&mut tx, context, &cid).await?;
    conversations::assert_turn_in_tx(&tx, &conversation, run_id, lease)?;
    let run = runtime::lock_run_in_tx(&mut tx, run_id, &cid).await?;
    runtime::interrupt_run_in_tx(&mut tx, &run).await?;
    conversations::release_turn_in_tx(&mut tx, &conversation, run_id, lease).await?;
    jobs::defer_unaccepted_in_tx(&mut tx, &run.job_id, run.job_lease_epoch).await?;
    tx.commit().await
}

pub async fn renew_delivery(
    pool: &MySqlPool,
    context: &AccessContext,
    run_id: &str,
    lease: u64,
    ttl_ms: u32,
) -> Result<()> {
    let cid = runtime::locate_run(pool, run_id).await?;
    let mut tx = AppTx::begin(pool).await?;
    let conversation = conversations::lock_conversation_in_tx(&mut tx, context, &cid).await?;
    conversations::renew_turn_in_tx(&mut tx, &conversation, run_id, lease, ttl_ms).await?;
    let run = runtime::lock_run_in_tx(&mut tx, run_id, &cid).await?;
    jobs::renew_lease_in_tx(&mut tx, &run.job_id, run.job_lease_epoch, ttl_ms).await?;
    tx.commit().await
}

fn completed_receipt(run: &runtime::LockedRun, commit_id: &str, fp: &str) -> Result<Option<Value>> {
    if let Some(commit) = &run.commit_id {
        if commit != commit_id || run.commit_fingerprint.as_deref() != Some(fp) {
            return Err(Error::new("idempotency_conflict"));
        }
        return Ok(Some(json!({"state":"finished","output_id":run.output_id})));
    }
    Ok(None)
}

pub async fn append_output(
    pool: &MySqlPool,
    context: &AccessContext,
    input: AppendOutput,
) -> Result<Value> {
    let cid = runtime::locate_run(pool, &input.run_id).await?;
    append_output_with_cid(pool, context, &cid, input).await
}

pub async fn append_output_with_cid(
    pool: &MySqlPool,
    context: &AccessContext,
    cid: &str,
    input: AppendOutput,
) -> Result<Value> {
    let mut tx = AppTx::begin(pool).await?;
    let conversation = conversations::lock_conversation_in_tx(&mut tx, context, cid).await?;
    conversations::assert_turn_in_tx(
        &tx,
        &conversation,
        &input.run_id,
        epoch(&input.lease_epoch)?,
    )?;
    let run = runtime::lock_run_in_tx(&mut tx, &input.run_id, cid).await?;
    if run.state != "running" {
        return Err(Error::new("lease_lost"));
    }
    runtime::append_output_in_tx(&mut tx, &run, epoch(&input.chunk_seq)?, &input.text).await?;
    let event_id = format!("{}-{}", run.attempt_id, input.chunk_seq);
    conversations::append_event_in_tx(&mut tx,&conversation,&event_id,"assistant_delta",json!({"output_id":run.output_id,"attempt_id":run.attempt_id,"chunk_seq":input.chunk_seq,"text":input.text})).await?;
    tx.commit().await?;
    Ok(json!({"chunk_seq":input.chunk_seq}))
}

async fn delivered_result_authority_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    run: &runtime::LockedRun,
) -> Result<Option<Value>> {
    let receipts = runtime::delivered_result_sources_in_tx(tx, run).await?;
    let mut direct = Vec::new();
    let mut historical = Vec::new();
    let mut evidence_ids = BTreeSet::new();
    for receipt in receipts {
        if let Some(query_id) = receipt["query_id"].as_str() {
            direct.push(json!({"query_id":query_id,"result_ref":receipt["result_ref"]}));
        }
        if let Some(results) = receipt["historical_results"]
            .as_array()
            .filter(|v| !v.is_empty())
        {
            historical.push(json!({"actual_sources":{"result_dependencies":results}}));
        }
        evidence_ids.extend(
            super::context_authority::items(&receipt["evidence_ids"])
                .iter()
                .map(|id| {
                    id.as_str()
                        .map(str::to_owned)
                        .ok_or(Error::new("unavailable"))
                })
                .collect::<Result<Vec<_>>>()?,
        );
    }
    if !evidence_ids.is_empty() {
        let ids = evidence_ids.into_iter().collect::<Vec<_>>();
        direct.extend(
            analysis::evidence_result_refs_in_tx(tx, ctx, &run.conversation_id, &ids).await?,
        );
    }
    if direct.is_empty() && historical.is_empty() {
        return Ok(None);
    }
    let mut snapshot =
        super::context_authority::from_sources(&json!({"result_dependencies":direct}))?;
    snapshot["historical_analyses"] = json!(historical);
    Ok(Some(snapshot))
}

pub async fn finish_run(
    pool: &MySqlPool,
    context: &AccessContext,
    input: FinishRun,
) -> Result<Value> {
    let cid = runtime::locate_run(pool, &input.run_id).await?;
    finish_run_with_cid(pool, context, &cid, input).await
}

pub async fn finish_run_with_cid(
    pool: &MySqlPool,
    context: &AccessContext,
    cid: &str,
    input: FinishRun,
) -> Result<Value> {
    let raw = serde_json::to_value(&input).map_err(|_| crate::types::Error::new("unavailable"))?;
    finish_run_raw_with_cid(pool, context, cid, FinishRunHeader::from(input), raw).await
}

pub async fn finish_run_raw_with_cid(
    pool: &MySqlPool,
    context: &AccessContext,
    cid: &str,
    input: FinishRunHeader,
    mut raw: Value,
) -> Result<Value> {
    normalize_finish_raw_for_fingerprint(&mut raw);
    let fp = fingerprint(&raw);
    let mut checkpoint = Some(raw["checkpoint"].take());
    let mut tx = AppTx::begin(pool).await?;
    let mut conversation = conversations::lock_conversation_in_tx(&mut tx, context, cid).await?;
    let mut run = runtime::lock_run_in_tx(&mut tx, &input.run_id, cid).await?;
    if let Some(receipt) = completed_receipt(&run, &input.commit_id, &fp)? {
        tx.commit().await?;
        return Ok(receipt);
    }
    let candidate_binding = input.output_binding.as_ref().or_else(|| {
        input.answer_parts.as_ref()?.last().and_then(|part| {
            part.finalized_by_sdk_tool_call_id
                .is_none()
                .then_some(part.output_binding.as_ref())
                .flatten()
        })
    });
    let candidate_sdk = input.answer_sdk_tool_call_id.as_deref().or_else(|| {
        let part = input.answer_parts.as_ref()?.last()?;
        part.finalized_by_sdk_tool_call_id
            .is_none()
            .then_some(part.answer_sdk_tool_call_id.as_deref())
            .flatten()
    });
    let candidate_rendered = input.rendered_answer_binding.as_ref().or_else(|| {
        input.answer_parts.as_ref()?.last().and_then(|part| {
            part.finalized_by_sdk_tool_call_id
                .is_none()
                .then_some(part.rendered_answer_binding.as_ref())
                .flatten()
        })
    });
    let checkpoint_prepared = if candidate_binding.is_some()
        || candidate_sdk.is_some()
        || candidate_rendered.is_some()
    {
        conversations::assert_turn_in_tx(
            &tx,
            &conversation,
            &input.run_id,
            epoch(&input.lease_epoch)?,
        )?;
        if let Some(binding) = candidate_binding {
            if !matches!(binding.stop_reason, StopReason::Stop) || !binding.tool_call_ids.is_empty()
            {
                return Err(Error::new("invalid_evidence"));
            }
            let original = runtime::read_bound_output_in_tx(&mut tx, &run, binding).await?;
            if input.final_text.as_deref() != Some(original.as_str()) {
                return Err(Error::new("chunk_gap"));
            }
        } else if let Some(sdk) = candidate_sdk {
            let tool = runtime::read_answer_tool_in_tx(&mut tx, &run, sdk)
                .await?
                .ok_or(Error::new("invalid_evidence"))?;
            if tool.state != "succeeded"
                || tool.receipt.as_ref().is_none_or(|receipt| {
                    receipt["tool_name"] != "present_analysis_answer"
                        || receipt["data"]["answer_text"].as_str() != input.final_text.as_deref()
                })
            {
                return Err(Error::new("invalid_evidence"));
            }
        } else if let Some(binding) = candidate_rendered {
            // 渲染候选按原prepare回执与chunk范围核验display；final_text即该份display。
            let (display, _) = runtime::read_rendered_in_tx(&mut tx, &run, binding).await?;
            if input.final_text.as_deref() != Some(display.as_str()) {
                return Err(Error::new("chunk_gap"));
            }
        }
        // 候选先进入宿主确认的恢复leaf；正式正文/来源/完成状态仍在最终事务原子提交。
        runtime::save_checkpoint_owned_in_tx(
            &mut tx,
            &run,
            checkpoint
                .take()
                .ok_or(crate::types::Error::new("unavailable"))?,
        )
        .await?;
        tx.commit().await?;
        if cfg!(debug_assertions)
            && std::env::var("DATA_AGENT_FAULT").as_deref() == Ok("after_output_checkpoint")
        {
            return Err(Error::new("unavailable"));
        }
        tx = AppTx::begin(pool).await?;
        conversation = conversations::lock_conversation_in_tx(&mut tx, context, cid).await?;
        run = runtime::lock_run_in_tx(&mut tx, &input.run_id, cid).await?;
        if let Some(receipt) = completed_receipt(&run, &input.commit_id, &fp)? {
            tx.commit().await?;
            return Ok(receipt);
        }
        true
    } else {
        false
    };
    let bound_answer = input.answer_parts.is_some()
        || input.control_delivery_ref.is_some()
        || input.answer_sdk_tool_call_id.is_some()
        || input.rendered_answer_binding.is_some();
    let delivered_results = if bound_answer {
        None
    } else {
        delivered_result_authority_in_tx(&mut tx, context, &run).await?
    };
    let data_toolset = std::env::var("DATA_AGENT_TOOLSET").as_deref() == Ok("data");
    let read_skills = if input.final_text.is_some() && input.control_delivery_ref.is_none() {
        Some(
            super::personal_assets::read_skill_authority_with_snapshot_in_tx(
                &mut tx,
                context,
                cid,
                &run.recovery_chain_id,
                run.authority_snapshot.as_ref(),
            )
            .await?,
        )
        .filter(super::context_authority::has_sources)
    } else {
        None
    };
    let checked_answer = if bound_answer || delivered_results.is_some() || read_skills.is_some() {
        // 在当前已锁事务内收集并核对本地结果权限；无平台查询结果依赖时免拆事务重锁。
        let mut keys = if bound_answer {
            super::task_answers::collect_run_result_keys_in_tx(&mut tx, &input.run_id, cid).await?
        } else {
            BTreeSet::new()
        };
        for snapshot in delivered_results.iter().chain(&read_skills) {
            keys.extend(super::context_authority::result_keys(snapshot, false)?);
        }
        let checked = if keys.is_empty() {
            let checked = super::context_authority::CheckedTextResults::default();
            for snapshot in delivered_results.iter().chain(&read_skills) {
                if !checked.allows(snapshot, false) {
                    return Err(Error::new("stale_context"));
                }
            }
            if let Some(authority) = &read_skills {
                super::personal_assets::assert_read_skill_authority_in_tx(
                    &mut tx, context, authority, &checked,
                )
                .await?;
            }
            checked
        } else {
            let key_list: Vec<_> = keys.into_iter().collect();
            let local = super::query_workflow::check_local_result_authorities_in_tx(
                &mut tx, context, &key_list,
            )
            .await?;
            tx.commit().await?;
            let mut checked = super::context_authority::CheckedTextResults::default();
            checked.finish_with_local(context, local, false).await?;
            for snapshot in delivered_results.iter().chain(&read_skills) {
                if !checked.allows(snapshot, false) {
                    return Err(Error::new("stale_context"));
                }
            }
            tx = AppTx::begin(pool).await?;
            conversation = conversations::lock_conversation_in_tx(&mut tx, context, cid).await?;
            run = runtime::lock_run_in_tx(&mut tx, &input.run_id, cid).await?;
            if let Some(receipt) = completed_receipt(&run, &input.commit_id, &fp)? {
                tx.commit().await?;
                return Ok(receipt);
            }
            if let Some(authority) = &read_skills {
                super::personal_assets::assert_read_skill_authority_in_tx(
                    &mut tx, context, authority, &checked,
                )
                .await?;
            }
            checked
        };
        Some(checked)
    } else {
        None
    };
    conversations::assert_turn_in_tx(
        &tx,
        &conversation,
        &input.run_id,
        epoch(&input.lease_epoch)?,
    )?;
    if data_toolset {
        conversations::assert_routed_in_tx(&mut tx, &conversation, &run.message_id).await?;
    }
    // 已冻结的前项不能借省略新字段落回单答案提交；宿主控制交付有独立引用。
    if input.answer_parts.is_none()
        && input.control_delivery_ref.is_none()
        && !runtime::read_answer_handoffs_in_tx(&mut tx, &run)
            .await?
            .is_empty()
    {
        return Err(Error::new("invalid_evidence"));
    }
    if input.answer_parts.is_some() && input.control_delivery_ref.is_some() {
        return Err(Error::new("invalid_input"));
    }
    // 控制交付只接回宿主已产生的成功回执投影，不信任客户端正文。
    let control_delivery = if let Some(reference) = &input.control_delivery_ref {
        Some(
            super::task_answers::stored_control_delivery_in_tx(
                &mut tx,
                &run,
                reference.fingerprint.as_str(),
            )
            .await?
            .ok_or(Error::new("invalid_evidence"))?,
        )
    } else {
        None
    };
    let final_start = input
        .final_start_chunk_seq
        .as_deref()
        .map(epoch)
        .transpose()?
        .unwrap_or(1);
    let output = if let Some(parts) = &input.answer_parts {
        if input.answer_sdk_tool_call_id.is_some() {
            return Err(Error::new("invalid_input"));
        }
        super::task_answers::compose_in_tx(
            &mut tx,
            context,
            &conversation,
            &run,
            parts,
            input.final_text.as_deref(),
            checked_answer
                .as_ref()
                .ok_or(crate::types::Error::new("invalid_input"))?,
            None,
        )
        .await?
    } else if control_delivery.is_some() {
        super::task_answers::compose_in_tx(
            &mut tx,
            context,
            &conversation,
            &run,
            &[],
            input.final_text.as_deref(),
            checked_answer
                .as_ref()
                .ok_or(crate::types::Error::new("invalid_input"))?,
            control_delivery.as_ref(),
        )
        .await?
    } else {
        let final_text = input
            .final_text
            .as_deref()
            .ok_or(Error::new("invalid_input"))?;
        let mut unit = if let Some(sdk_id) = &input.answer_sdk_tool_call_id {
            let (_, unit) = super::task_answers::single_answer_in_tx(
                &mut tx,
                context,
                &conversation,
                &run,
                sdk_id,
                checked_answer
                    .as_ref()
                    .ok_or(crate::types::Error::new("invalid_input"))?,
            )
            .await?;
            if unit.text != final_text {
                return Err(Error::new("invalid_evidence"));
            }
            // 来源核验、片段和正式正文同事务，不先广播未经最终核验的delta。
            runtime::append_output_in_tx(&mut tx, &run, final_start, final_text).await?;
            unit
        } else if let Some(binding) = &input.rendered_answer_binding {
            let (_, unit) = super::task_answers::rendered_answer_in_tx(
                &mut tx,
                context,
                &conversation,
                &run,
                binding,
                checked_answer
                    .as_ref()
                    .ok_or(crate::types::Error::new("invalid_input"))?,
            )
            .await?;
            if unit.text != final_text {
                return Err(Error::new("invalid_evidence"));
            }
            // 展示chunks在流式期间已按展示文本追加；此处不再重复写入，
            // chunk范围与正文一致性已由read_rendered_in_tx按原prepare回执核验。
            unit
        } else {
            runtime::OutputReadUnit {
                text: final_text.to_owned(),
                authorities: vec![if data_toolset {
                    super::context_authority::generated_text_authority_from_snapshot(
                        run.authority_snapshot.as_ref(),
                    )?
                } else {
                    super::context_authority::empty()
                }],
                result_dependencies: Vec::new(),
                chunk_range: None,
                answer_sdk_tool_call_id: None,
                prepared_sdk_tool_call_id: None,
            }
        };
        if let Some(binding) = &input.output_binding {
            let persisted = runtime::read_bound_output_in_tx(&mut tx, &run, binding).await?;
            if persisted != final_text {
                return Err(Error::new("chunk_gap"));
            }
            unit.chunk_range = Some(runtime::OutputChunkRange::from_binding(binding)?);
        } else if input.rendered_answer_binding.is_none() {
            let (persisted, range) =
                runtime::read_output_text_in_tx(&mut tx, &run, final_start).await?;
            if persisted != final_text {
                return Err(Error::new("chunk_gap"));
            }
            unit.chunk_range = Some(range);
        }
        runtime::FinalOutput::compose(vec![unit])
    };
    if !checkpoint_prepared {
        runtime::save_checkpoint_owned_in_tx(
            &mut tx,
            &run,
            checkpoint
                .take()
                .ok_or(crate::types::Error::new("unavailable"))?,
        )
        .await?;
    }
    if let Some(parts) = &input.answer_parts {
        runtime::save_output_answer_parts_in_tx(
            &mut tx,
            &run,
            &serde_json::to_value(parts).map_err(|_| crate::types::Error::new("unavailable"))?,
        )
        .await?;
    }
    runtime::commit_run_in_tx(&mut tx, &run, &input.commit_id, &fp, &output).await?;
    if data_toolset {
        // 无parts提交不能把范围不同的多个任务一起结清；范围确实一致才允许自然综合。
        // 宿主结果通知沿原query/condition推进，不要求它为历史任务补交parts。
        // 旧answer_sdk单份与rendered单份同属无parts提交，沿用同一范围门，不只豁免旧回执。
        let notification_query_id = if input.answer_parts.is_none() {
            conversations::result_query_for_message_in_tx(&mut tx, cid, &run.message_id).await?
        } else {
            None
        };
        let mut refs = if let Some(parts) = &input.answer_parts {
            parts
                .iter()
                .map(|part| {
                    serde_json::to_value(&part.task_ref).map_err(|_| Error::new("unavailable"))
                })
                .collect::<Result<_>>()?
        } else if let Some(query_id) = notification_query_id {
            // 宿主结果唤醒的交付只推进原查询版本；route到当前任务不能把旧结果升级为新答案。
            vec![queries::read_in_tx(&mut tx, context, &query_id).await?]
        } else {
            let loaded = runtime::delivery_task_refs_in_tx(&mut tx, &run).await?;
            if input.control_delivery_ref.is_none() {
                super::task_answers::assert_natural_scope_with_refs_in_tx(
                    &mut tx,
                    &conversation,
                    &loaded,
                )
                .await?;
            }
            loaded
        };
        if let Some(checked) = &checked_answer
            && let Some(reference) = super::task_answers::covered_notification_in_tx(
                &mut tx,
                context,
                &conversation,
                &run,
                &output.adopted_answer_tools(),
                checked,
            )
            .await?
            && !refs.iter().any(|existing| {
                existing["task_id"] == reference["task_id"]
                    && existing["condition_version"] == reference["condition_version"]
            })
        {
            refs.push(reference);
        }
        analysis::lock_tasks_in_tx(&mut tx, cid).await?;
        // 仅控制确认不结清分析：未被冻结正文解释的任务只推进等待相位，
        // 分析完成仍由真实交付的分析正文或结果通知推进。
        let frozen_refs: std::collections::BTreeSet<(String, String)> =
            if input.control_delivery_ref.is_some() {
                runtime::read_answer_handoffs_in_tx(&mut tx, &run)
                    .await?
                    .iter()
                    .filter_map(|handoff| {
                        let task_ref = &handoff["reference"]["task_ref"];
                        Some((
                            task_ref["task_id"].as_str()?.to_owned(),
                            task_ref["condition_version"].as_str()?.to_owned(),
                        ))
                    })
                    .collect()
            } else {
                Default::default()
            };
        let mut seen_task_refs = std::collections::HashSet::with_capacity(refs.len());
        for reference in refs {
            let task_id = reference["task_id"]
                .as_str()
                .ok_or(Error::new("invalid_input"))?;
            let version_str = reference["condition_version"]
                .as_str()
                .ok_or(Error::new("invalid_input"))?;
            if !seen_task_refs.insert((task_id.to_owned(), version_str.to_owned())) {
                continue;
            }
            let version = epoch(version_str)?;
            let task = analysis::read_task_in_tx(&mut tx, cid, task_id).await?;
            // 回答只属于提交时的原条件版本；开放澄清和其他查询仍保留可操作阶段。
            if task["condition_version"] == reference["condition_version"]
                && task["phase"] != "waiting_clarification"
            {
                let next_phase = match queries::task_waiting_phase_in_tx(&mut tx, task_id, version)
                    .await?
                {
                    Some(phase) => Some(phase),
                    None if input.control_delivery_ref.is_none()
                        || frozen_refs.contains(&(task_id.to_owned(), version_str.to_owned())) =>
                    {
                        Some("answered")
                    }
                    // 控制确认覆盖且无等待相位：分析义务未被解释，保持原相位等待结果通知。
                    None => None,
                };
                if let Some(phase) = next_phase
                    && task["phase"] != phase
                {
                    analysis::set_phase_in_tx(&mut tx, task_id, version, phase).await?;
                }
            }
        }
    }
    conversations::commit_consumption_in_tx(&mut tx, &conversation, &run.message_id).await?;
    conversations::append_event_in_tx(
        &mut tx,
        &conversation,
        &id(),
        "assistant_committed",
        json!({"output_id":run.output_id,"attempt_id":run.attempt_id,"text":output.text}),
    )
    .await?;
    conversations::release_turn_in_tx(&mut tx, &conversation, &input.run_id, run.lease_epoch)
        .await?;
    jobs::settle_in_tx(&mut tx, &run.job_id, run.job_lease_epoch).await?;
    tx.commit().await?;
    Ok(json!({"state":"finished","output_id":run.output_id}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finish_run_raw_fingerprint_matches_typed_finish_run() {
        let raw_samples = [
            json!({
                "run_id": "run-1",
                "lease_epoch": "1",
                "commit_id": "commit-1",
                "final_text": "合成结论",
                "checkpoint": {
                    "sdk_version": "1.4.0",
                    "leaf_id": "leaf-1",
                    "entries": [{"type": "message", "id": "m1"}],
                    "authority_revision": null
                }
            }),
            json!({
                "run_id": "run-2",
                "lease_epoch": "2",
                "commit_id": "commit-2",
                "final_text": "带绑定正文",
                "output_binding": {
                    "attempt_id": "att-1",
                    "entry_id": "entry-1",
                    "stop_reason": "stop",
                    "tool_call_ids": [],
                    "first_chunk_seq": "1",
                    "last_chunk_seq": "2",
                    "text_sha256": "a".repeat(64)
                },
                "checkpoint": {
                    "sdk_version": "1.4.0",
                    "leaf_id": null,
                    "entries": [],
                    "branch_tool_call_ids": ["tc-1"]
                }
            }),
        ];
        for mut raw in raw_samples {
            let typed: FinishRun =
                crate::contracts::decode_ref("FinishRun", &raw).expect("valid FinishRun");
            let typed_fp = fingerprint(&serde_json::to_value(&typed).unwrap());
            normalize_finish_raw_for_fingerprint(&mut raw);
            let raw_fp = fingerprint(&raw);
            assert_eq!(raw_fp, typed_fp);
        }
    }
}
