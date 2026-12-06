use super::*;

pub struct BatchEntryRequest<'a> {
    pub object_id: &'a str,
    pub version: u64,
    pub record: &'a str,
    pub entry_id: &'a str,
    pub path: &'a str,
    pub offset: u64,
    pub length: u64,
    pub content_hash: Option<&'a str>,
}

pub enum BatchEntryResult {
    Hit(Value),
    Miss,
    Fallback,
}

// 批量窄读非陈述条目窗口：单次 SQL 合并对象头、权限/范围核验、单条目定位与 SUBSTRING 裁剪，
// 不下发整对象正文或未选中条目（保持 check-retrieval-entry-read 窄读字节不变量）。
// 仅在依赖映射完备且无非文档有效陈述时走快路，其余条目返回 Fallback 交回原 read_entries_in_tx。
pub async fn read_entries_batch_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    requests: &[BatchEntryRequest<'_>],
    scope: &crate::search_scope::KnowledgeSearchScope,
) -> Result<Vec<BatchEntryResult>> {
    if requests.is_empty() {
        return Ok(Vec::new());
    }
    let mut sql = sqlx::QueryBuilder::<sqlx::MySql>::new("WITH req AS (");
    for (index, item) in requests.iter().enumerate() {
        if index == 0 {
            sql.push("SELECT CAST(")
                .push_bind(index as u64)
                .push(" AS UNSIGNED) AS req_idx,")
                .push_bind(item.object_id)
                .push(" AS obj_id,CAST(")
                .push_bind(item.version)
                .push(" AS UNSIGNED) AS ver,")
                .push_bind(item.entry_id)
                .push(" AS eid,")
                .push_bind(item.path)
                .push(" AS epath,CAST(")
                .push_bind(item.offset)
                .push(" AS UNSIGNED) AS req_off,CAST(")
                .push_bind(item.length)
                .push(" AS UNSIGNED) AS req_len");
        } else {
            sql.push(" UNION ALL SELECT CAST(")
                .push_bind(index as u64)
                .push(" AS UNSIGNED),")
                .push_bind(item.object_id)
                .push(",CAST(")
                .push_bind(item.version)
                .push(" AS UNSIGNED),")
                .push_bind(item.entry_id)
                .push(",")
                .push_bind(item.path)
                .push(",CAST(")
                .push_bind(item.offset)
                .push(" AS UNSIGNED),CAST(")
                .push_bind(item.length)
                .push(" AS UNSIGNED)");
        }
    }
    sql.push(
        ") SELECT req.req_idx,j.ord,k.name,k.kind,k.source_id,k.updated_by,\
         JSON_UNQUOTE(JSON_EXTRACT(k.body,'$.source_version')) AS source_version,\
         JSON_EXTRACT(k.body,'$.related_ids') AS related_ids,\
         JSON_LENGTH(JSON_EXTRACT(k.body,'$.entries')) AS entry_count,\
         CHAR_LENGTH(JSON_UNQUOTE(JSON_EXTRACT(j.e,'$.effective_value'))) AS total_chars,\
         COALESCE(k.kind<>'document' AND JSON_TYPE(\
           CASE WHEN JSON_TYPE(JSON_EXTRACT(j.e,'$.human_override'))='OBJECT' THEN JSON_EXTRACT(j.e,'$.human_override.statements')\
                WHEN JSON_TYPE(JSON_EXTRACT(j.e,'$.suggestion.value'))='STRING' THEN JSON_EXTRACT(j.e,'$.suggestion.statements')\
                ELSE JSON_EXTRACT(j.e,'$.source_facts.statements') END\
         )='ARRAY' AND JSON_LENGTH(\
           CASE WHEN JSON_TYPE(JSON_EXTRACT(j.e,'$.human_override'))='OBJECT' THEN JSON_EXTRACT(j.e,'$.human_override.statements')\
                WHEN JSON_TYPE(JSON_EXTRACT(j.e,'$.suggestion.value'))='STRING' THEN JSON_EXTRACT(j.e,'$.suggestion.statements')\
                ELSE JSON_EXTRACT(j.e,'$.source_facts.statements') END\
         )>0, 0) AS has_non_doc_statements,\
         JSON_OBJECT(\
           'entry_id',JSON_EXTRACT(j.e,'$.entry_id'),\
           'path',JSON_EXTRACT(j.e,'$.path'),\
           'label',JSON_EXTRACT(j.e,'$.label'),\
           'review_state',JSON_EXTRACT(j.e,'$.review_state'),\
           'effective_value',SUBSTRING(JSON_UNQUOTE(JSON_EXTRACT(j.e,'$.effective_value')),req.req_off+1,req.req_len),\
           'content_page',JSON_OBJECT('offset',req.req_off,'total_chars',CHAR_LENGTH(JSON_UNQUOTE(JSON_EXTRACT(j.e,'$.effective_value')))),\
           'source_facts',JSON_OBJECT('source_id',JSON_EXTRACT(j.e,'$.source_facts.source_id'),'version',JSON_EXTRACT(j.e,'$.source_facts.version')),\
           'suggestion',JSON_OBJECT(),\
           'human_override',IF(JSON_TYPE(JSON_EXTRACT(j.e,'$.human_override'))='OBJECT',JSON_OBJECT('has_override',TRUE),NULL),\
           'effective_structure',JSON_EXTRACT(j.e,'$.effective_structure')\
         ) AS entry_json \
         FROM req \
         JOIN knowledge_objects AS k ON k.id=req.obj_id AND k.space_id=",
    );
    sql.push_bind(&ctx.space_id).push(
        " AND k.version=req.ver AND k.state='enabled' \
         JOIN JSON_TABLE(k.body,'$.entries[*]' COLUMNS(ord FOR ORDINALITY,e JSON PATH '$')) AS j \
           ON BINARY JSON_UNQUOTE(JSON_EXTRACT(j.e,'$.entry_id'))=BINARY req.eid \
           AND BINARY JSON_UNQUOTE(JSON_EXTRACT(j.e,'$.path'))=BINARY req.epath \
           AND JSON_TYPE(JSON_EXTRACT(j.e,'$.effective_value'))='STRING' \
           AND BINARY COALESCE(JSON_UNQUOTE(JSON_EXTRACT(j.e,'$.path')),'') NOT IN ('ddl','etl') \
         WHERE TRUE",
    );
    scope.push_constraints(&mut sql, "k.id", "k.kind", "k.body");
    push_table_access(&mut sql, ctx);

    // 避免大 JSON 正文在 MySQL 侧 filesort 触发 HY001 Out of sort memory，在 Rust 侧按 (req_idx, ord) 排序。
    let raw_rows = sql.build().fetch_all(tx.connection()).await?;
    let mut rows = Vec::with_capacity(raw_rows.len());
    for row in raw_rows {
        let req_idx = row.try_get::<u64, _>("req_idx")? as usize;
        let ord = row.try_get::<i64, _>("ord")?;
        rows.push((req_idx, ord, row));
    }
    rows.sort_by_key(|(req_idx, ord, _)| (*req_idx, *ord));

    let mut results: Vec<BatchEntryResult> = (0..requests.len())
        .map(|_| BatchEntryResult::Miss)
        .collect();
    let mut handled = vec![false; requests.len()];

    for (req_idx, _ord, row) in rows {
        if req_idx >= requests.len() {
            continue;
        }
        let has_non_doc_statements = row.try_get::<i64, _>("has_non_doc_statements")? != 0;
        if has_non_doc_statements {
            results[req_idx] = BatchEntryResult::Fallback;
            handled[req_idx] = true;
            continue;
        }
        if handled[req_idx] {
            continue;
        }
        handled[req_idx] = true;

        let req = &requests[req_idx];
        let entry_json = row.get::<sqlx::types::Json<Value>, _>("entry_json").0;
        let total_chars = row.get::<i64, _>("total_chars") as usize;
        let offset = req.offset as usize;
        let length = req.length as usize;
        if length == 0 || length > crate::types::KNOWLEDGE_WINDOW || total_chars == 0 {
            continue;
        }

        // 与 read_entries_in_tx 相同的规范步长窗口核验：最多只需核对覆盖 offset 的 1–2 个步长起点。
        let stride = crate::types::KNOWLEDGE_STRIDE;
        let window = crate::types::KNOWLEDGE_WINDOW;
        let object_ref = json!({"id": req.object_id, "version": req.version.to_string()});
        let unit = json!({
            "entry_id": entry_json["entry_id"],
            "path": entry_json["path"],
            "statement_id": null,
        });
        let hi_local = (offset / stride) * stride;
        let mut locals = Vec::with_capacity(2);
        if hi_local >= stride {
            locals.push(hi_local - stride);
        }
        locals.push(hi_local);
        let mut window_valid = false;
        for local in locals {
            if local >= total_chars {
                continue;
            }
            let end = local + window.min(total_chars - local);
            if offset < local || offset >= end {
                continue;
            }
            if crate::types::knowledge_record_id(&ctx.space_id, &object_ref, &unit, local)
                != req.record
            {
                continue;
            }
            if length <= end - offset {
                window_valid = true;
            }
            break;
        }
        if !window_valid {
            continue;
        }
        let text = entry_json["effective_value"].as_str().unwrap_or("");
        if text.chars().count() != length
            || req
                .content_hash
                .is_some_and(|hash| hash != fingerprint(&json!(text)))
        {
            continue;
        }

        results[req_idx] = BatchEntryResult::Hit(json!({
            "id": req.object_id,
            "kind": row.get::<String, _>("kind"),
            "name": row.get::<String, _>("name"),
            "version": req.version.to_string(),
            "state": "enabled",
            "related_ids": row
                .get::<Option<sqlx::types::Json<Value>>, _>("related_ids")
                .map(|v| v.0)
                .unwrap_or(json!([])),
            "source_id": row.get::<Option<String>, _>("source_id"),
            "source_version": row.get::<Option<String>, _>("source_version"),
            "updated_by": row.get::<String, _>("updated_by"),
            "entries": [entry_json],
            "entries_total": row.get::<i64, _>("entry_count"),
            "required_sources": [],
            "statement_dependencies": [],
        }));
    }
    Ok(results)
}
