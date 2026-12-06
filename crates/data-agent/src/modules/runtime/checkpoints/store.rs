use super::*;

// delivery_input 给出本轮的会话及恢复链；检查点只读取已选链的正文。
pub(crate) const DELIVERY_HISTORY_SQL: &str = "history_chain AS (
    SELECT COALESCE(
        (SELECT recovery_chain_id FROM pi_checkpoints WHERE recovery_chain_id=i.recovery_chain_id),
        (SELECT r.recovery_chain_id FROM agent_runs r JOIN pi_checkpoints c
           ON c.recovery_chain_id=r.recovery_chain_id
           WHERE r.conversation_id=i.conversation_id AND r.state='finished'
           ORDER BY r.lease_epoch DESC LIMIT 1)) AS recovery_chain_id,
        i.recovery_chain_id AS input_chain,i.conversation_id
    FROM delivery_input i
), delivery_history AS (
    SELECT p.checkpoint,h.recovery_chain_id AS checkpoint_chain,h.input_chain,
       (SELECT JSON_ARRAYAGG(JSON_OBJECT('sequence',answer_part_sequence,'handoff',answer_handoff))
        FROM tool_calls WHERE conversation_id=h.conversation_id AND recovery_chain_id=h.input_chain
          AND state='succeeded' AND answer_part_sequence IS NOT NULL) AS handoffs,
       (SELECT JSON_ARRAYAGG(JSON_EXTRACT(receipt,'$.context_reset'))
        FROM tool_calls WHERE conversation_id=h.conversation_id AND recovery_chain_id=h.input_chain
          AND state='succeeded' AND JSON_TYPE(JSON_EXTRACT(receipt,'$.context_reset'))='OBJECT') AS task_resets
    FROM history_chain h LEFT JOIN pi_checkpoints p ON p.recovery_chain_id=h.recovery_chain_id
)";

pub(crate) fn decode_delivery_history(
    row: &sqlx::mysql::MySqlRow,
) -> Result<super::super::DeliveryHistory> {
    #[derive(serde::Deserialize)]
    struct Handoff {
        sequence: u64,
        handoff: Value,
    }
    let mut handoffs = row
        .try_get::<Option<sqlx::types::Json<Vec<Handoff>>>, _>("handoffs")?
        .map_or_else(Vec::new, |value| value.0);
    handoffs.sort_by_key(|part| part.sequence);
    Ok(super::super::DeliveryHistory {
        checkpoint: row
            .get::<Option<sqlx::types::Json<Value>>, _>("checkpoint")
            .map(|v| v.0),
        same_input: row.get::<Option<String>, _>("checkpoint_chain").as_ref()
            == Some(&row.get::<String, _>("input_chain")),
        task_resets: row
            .get::<Option<sqlx::types::Json<Vec<Value>>>, _>("task_resets")
            .map_or_else(Vec::new, |v| v.0),
        answer_handoffs: handoffs.into_iter().map(|part| part.handoff).collect(),
    })
}
pub(in crate::modules::runtime) async fn bind_legacy_delivery_checkpoint(
    tx: &mut AppTx<'_>,
    run_id: &str,
    checkpoint: &Value,
) -> Result<()> {
    sqlx::query("UPDATE agent_runs SET legacy_delivery_checkpoint=? WHERE id=? AND legacy_delivery_checkpoint IS NULL")
        .bind(sqlx::types::Json(checkpoint)).bind(run_id).execute(tx.connection()).await?;
    Ok(())
}
pub(crate) fn push_legacy_checkpoint_run(sql: &mut sqlx::QueryBuilder<sqlx::MySql>, run: &str) {
    sql.push("WITH checkpoint_run AS (SELECT id,conversation_id,message_id,state,legacy_delivery_checkpoint
        FROM agent_runs WHERE id=")
        .push_bind(run)
        .push(") ");
}
pub(in crate::modules::runtime) async fn save_checkpoint(
    tx: &mut AppTx<'_>,
    run: &LockedRun,
    value: &Value,
) -> Result<()> {
    tx.assert_snapshot(&run.transaction_id)?;
    let mut value = value.clone();
    if let Some(authority) = read_authority_in_tx(tx, &run.id).await? {
        value["authority_revision"] = json!(crate::types::fingerprint(&authority));
        value["authority_snapshot"] = authority;
    }
    sqlx::query("INSERT INTO pi_checkpoints(recovery_chain_id,checkpoint) VALUES(?,?) ON DUPLICATE KEY UPDATE checkpoint=VALUES(checkpoint),version=version+1").bind(&run.recovery_chain_id).bind(sqlx::types::Json(value)).execute(tx.connection()).await?;
    Ok(())
}

// 复用 LockedRun 已加载的 authority_snapshot 并直接消耗 owned 检查点，省去整份 JSON 深拷贝和重查 agent_runs。
pub(in crate::modules::runtime) async fn save_checkpoint_owned(
    tx: &mut AppTx<'_>,
    run: &LockedRun,
    mut value: Value,
) -> Result<()> {
    tx.assert_snapshot(&run.transaction_id)?;
    if let Some(authority) = &run.authority_snapshot {
        value["authority_revision"] = json!(crate::types::fingerprint(authority));
        value["authority_snapshot"] = authority.clone();
    }
    sqlx::query("INSERT INTO pi_checkpoints(recovery_chain_id,checkpoint) VALUES(?,?) ON DUPLICATE KEY UPDATE checkpoint=VALUES(checkpoint),version=version+1")
        .bind(&run.recovery_chain_id)
        .bind(sqlx::types::Json(value))
        .execute(tx.connection())
        .await?;
    Ok(())
}

// 按已锁定的 LockedRun 同步落盘权威快照并更新内存副本，直接按 recovery_chain_id 更新检查点，省去 JOIN。
pub(in crate::modules::runtime) async fn save_run_authority(
    tx: &mut AppTx<'_>,
    run: &mut LockedRun,
    snapshot: Value,
) -> Result<()> {
    tx.assert_snapshot(&run.transaction_id)?;
    sqlx::query("UPDATE agent_runs SET authority_snapshot=? WHERE id=?")
        .bind(sqlx::types::Json(&snapshot))
        .bind(&run.id)
        .execute(tx.connection())
        .await?;
    sqlx::query("UPDATE pi_checkpoints SET checkpoint=JSON_SET(checkpoint,'$.authority_snapshot',CAST(? AS JSON),'$.authority_revision',?),version=version+1 WHERE recovery_chain_id=?")
        .bind(sqlx::types::Json(&snapshot))
        .bind(crate::types::fingerprint(&snapshot))
        .bind(&run.recovery_chain_id)
        .execute(tx.connection())
        .await?;
    run.authority_snapshot = Some(snapshot);
    Ok(())
}

// 单条 INSERT 写入工具登记、任务绑定与答案交接，替代 INSERT + 两次 UPDATE。
pub(in crate::modules::runtime) async fn insert_tool_full(
    tx: &mut AppTx<'_>,
    run: &LockedRun,
    sdk_id: &str,
    fp: &str,
    name: &str,
    task: Option<&(String, u64)>,
    handoff: Option<&Value>,
) -> Result<String> {
    tx.assert_snapshot(&run.transaction_id)?;
    let operation_id = id();
    sqlx::query(
        "INSERT INTO tool_calls(operation_id,conversation_id,recovery_chain_id,sdk_tool_call_id,origin_run_id,tool_contract_version,tool_name,arguments_fingerprint,state,created_at,task_id,task_condition_version,execution_started,answer_handoff) VALUES(?,?,?,?,?,?,?,?,'registered',UTC_TIMESTAMP(3),?,?,FALSE,?)",
    )
    .bind(&operation_id)
    .bind(&run.conversation_id)
    .bind(&run.recovery_chain_id)
    .bind(sdk_id)
    .bind(&run.id)
    .bind(run.tool_contract_version)
    .bind(name)
    .bind(fp)
    .bind(task.map(|(id, _)| id.as_str()))
    .bind(task.map(|(_, version)| *version))
    .bind(handoff.map(sqlx::types::Json))
    .execute(tx.connection())
    .await?;
    Ok(operation_id)
}

// 单条条件 INSERT 顺序追加输出片段；非连续或重放时返回 false，由调用方回落完整幂等/缺口核验。
pub(in crate::modules::runtime) async fn insert_chunk_next(
    tx: &mut AppTx<'_>,
    run: &LockedRun,
    seq: u64,
    body: &str,
) -> Result<bool> {
    tx.assert_snapshot(&run.transaction_id)?;
    let result = sqlx::query(
        "INSERT INTO output_chunks(attempt_id,chunk_seq,body) SELECT ?,?,? FROM (SELECT COALESCE(MAX(chunk_seq),0)+1 AS next_seq FROM output_chunks WHERE attempt_id=?) AS _seq WHERE next_seq=?",
    )
    .bind(&run.attempt_id)
    .bind(seq)
    .bind(body)
    .bind(&run.attempt_id)
    .bind(seq)
    .execute(tx.connection())
    .await?;
    Ok(result.rows_affected() == 1)
}

pub async fn delivery_task_refs_in_tx(tx: &mut AppTx<'_>, run: &LockedRun) -> Result<Vec<Value>> {
    // 仅提取去重的 (task_id, condition_version)，避免单轮多次 update_analysis_task 触发重复任务推进查询。
    let rows = sqlx::query(
        "SELECT DISTINCT JSON_UNQUOTE(JSON_EXTRACT(t.receipt,'$.data.task_id')) AS tid,\
         JSON_UNQUOTE(JSON_EXTRACT(t.receipt,'$.data.condition_version')) AS cv \
         FROM tool_calls t JOIN agent_runs r ON r.id=t.origin_run_id \
         WHERE r.recovery_chain_id=? AND t.state='succeeded' \
         AND t.tool_name='update_analysis_task' AND t.receipt IS NOT NULL",
    )
    .bind(&run.recovery_chain_id)
    .fetch_all(tx.connection())
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|row| {
            let tid: Option<String> = row.get("tid");
            let cv: Option<String> = row.get("cv");
            tid.zip(cv)
                .map(|(t, v)| json!({"task_id": t, "condition_version": v}))
        })
        .collect())
}

// 只读预检收集本 run 的来源权威（run.authority_snapshot + 已冻结 handoff + control_delivery），
// 不加 FOR UPDATE 锁且不拉取无关大回执。
pub(in crate::modules::runtime) async fn read_run_authority_sources(
    tx: &mut AppTx<'_>,
    run_id: &str,
    cid: &str,
) -> Result<Vec<Value>> {
    let run_row = sqlx::query(
        "SELECT recovery_chain_id,authority_snapshot FROM agent_runs WHERE id=? AND conversation_id=?",
    )
    .bind(run_id)
    .bind(cid)
    .fetch_optional(tx.connection())
    .await?
    .ok_or(Error::new("not_available"))?;
    let chain: String = run_row.get("recovery_chain_id");
    let authority = run_row
        .get::<Option<sqlx::types::Json<Value>>, _>("authority_snapshot")
        .map(|v| v.0)
        .ok_or(Error::new("stale_context"))?;
    let mut authorities = Vec::with_capacity(4);
    authorities.push(authority);
    let rows = sqlx::query(
        "SELECT IF(answer_part_sequence IS NOT NULL,JSON_EXTRACT(answer_handoff,'$.authority'),NULL) AS handoff_authority, \
         JSON_EXTRACT(receipt,'$.control_delivery.text_authority') AS control_authority \
         FROM tool_calls WHERE conversation_id=? AND recovery_chain_id=? AND state='succeeded' \
         AND (answer_part_sequence IS NOT NULL OR JSON_TYPE(JSON_EXTRACT(receipt,'$.control_delivery.text_authority'))='OBJECT')",
    )
    .bind(cid)
    .bind(&chain)
    .fetch_all(tx.connection())
    .await?;
    for row in rows {
        if let Some(a) = row.get::<Option<sqlx::types::Json<Value>>, _>("handoff_authority") {
            authorities.push(a.0);
        }
        if let Some(a) = row.get::<Option<sqlx::types::Json<Value>>, _>("control_authority") {
            authorities.push(a.0);
        }
    }
    Ok(authorities)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn checkpoint_selection_preserves_large_history_and_latest_valid_run() {
        let url = std::env::var("DATA_AGENT_DATABASE_URL").expect("isolated MySQL fixture");
        let cid = std::env::var("DATA_AGENT_TEST_CONVERSATION_ID").expect("completed seed run");
        let pool = MySqlPool::connect(&url).await.unwrap();
        let mut tx = AppTx::begin(&pool).await.unwrap();
        sqlx::query("SET SESSION sort_buffer_size=262144")
            .execute(tx.connection())
            .await
            .unwrap();
        let buffer: u64 = sqlx::query_scalar("SELECT @@SESSION.sort_buffer_size")
            .fetch_one(tx.connection())
            .await
            .unwrap();
        assert_eq!(buffer, 262144);
        let seed: String = sqlx::query_scalar(
            "SELECT id FROM agent_runs WHERE conversation_id=? AND state='finished' LIMIT 1",
        )
        .bind(&cid)
        .fetch_one(tx.connection())
        .await
        .unwrap();
        let mut expected = None;
        let mut own_chain = None;
        for (epoch, state, has_checkpoint) in [
            (10, "finished", true),
            (20, "finished", true),
            (30, "finished", false),
            (40, "running", true),
            (50, "failed", true),
        ] {
            let run = id();
            let chain = id();
            sqlx::query("INSERT INTO agent_runs(id,conversation_id,message_id,recovery_chain_id,budget_scope_id,lease_epoch,state,job_id,job_lease_epoch,output_id,attempt_id,created_at) SELECT ?,conversation_id,message_id,?,budget_scope_id,?,?,job_id,job_lease_epoch,output_id,attempt_id,TIMESTAMPADD(SECOND,?,created_at) FROM agent_runs WHERE id=?")
                .bind(&run).bind(&chain).bind(epoch).bind(state).bind(-epoch).bind(&seed)
                .execute(tx.connection()).await.unwrap();
            if has_checkpoint {
                let value = json!({"epoch":epoch,"history":"合成历史".repeat(60000)});
                assert!(serde_json::to_vec(&value).unwrap().len() > 512 * 1024);
                sqlx::query("INSERT INTO pi_checkpoints(recovery_chain_id,checkpoint) VALUES(?,?)")
                    .bind(&chain)
                    .bind(sqlx::types::Json(&value))
                    .execute(tx.connection())
                    .await
                    .unwrap();
                if epoch == 20 {
                    expected = Some(value);
                } else if epoch == 40 {
                    own_chain = Some((chain, value));
                }
            }
        }
        let history = test_delivery_history(&mut tx, &cid, "new-input", false).await;
        assert_eq!(history.checkpoint, expected);
        assert!(!history.same_input);
        let (chain, own) = own_chain.unwrap();
        let history = test_delivery_history(&mut tx, &cid, &chain, false).await;
        assert_eq!(history.checkpoint, Some(own));
        assert!(history.same_input);
        assert!(
            test_delivery_history(&mut tx, &id(), "new-input", false)
                .await
                .checkpoint
                .is_none()
        );
        // 优化器可能先读取检查点表；强制该合法连接顺序，稳定覆盖宽 JSON 排序的反例。
        let actual = test_delivery_history(&mut tx, &cid, "new-input", true).await;
        assert_eq!(actual.checkpoint, expected);
        // 不提交夹具行，后续仍验证原始会话的迁移和续聊。
        drop(tx);
        pool.close().await;
    }

    async fn test_delivery_history(
        tx: &mut AppTx<'_>,
        cid: &str,
        chain: &str,
        checkpoint_first: bool,
    ) -> super::super::super::DeliveryHistory {
        let history = if checkpoint_first {
            DELIVERY_HISTORY_SQL.replace(
                "SELECT r.recovery_chain_id",
                "SELECT /*+ JOIN_ORDER(c,r) */ r.recovery_chain_id",
            )
        } else {
            DELIVERY_HISTORY_SQL.to_owned()
        };
        let mut sql = sqlx::QueryBuilder::<sqlx::MySql>::new("WITH delivery_input AS (SELECT ");
        sql.push_bind(cid)
            .push(" AS conversation_id,")
            .push_bind(chain)
            .push(" AS recovery_chain_id),")
            .push(history)
            .push(" SELECT * FROM delivery_history");
        let row = sql.build().fetch_one(tx.connection()).await.unwrap();
        decode_delivery_history(&row).unwrap()
    }
}
