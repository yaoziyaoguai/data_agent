use crate::{persistence::AppTx, types::Result};
use serde_json::Value;
pub async fn index_in_tx(tx: &mut AppTx<'_>, space: &str, object: &Value) -> Result<()> {
    sqlx::query("INSERT INTO retrieval_documents(object_id,space_id,version,body) VALUES(?,?,?,?) ON DUPLICATE KEY UPDATE body=IF(version<=VALUES(version),VALUES(body),body),version=GREATEST(version,VALUES(version)),indexed_at=UTC_TIMESTAMP(3)")
        .bind(object["id"].as_str()).bind(space).bind(crate::types::epoch(object["version"].as_str().unwrap_or("0"))?).bind(sqlx::types::Json(object)).execute(tx.connection()).await?;
    Ok(())
}

// 批量写入检索投影，保持与单对象 index_in_tx 相同的单调版本更新语义。
pub async fn index_batch_in_tx(tx: &mut AppTx<'_>, space: &str, objects: &[&Value]) -> Result<()> {
    if objects.is_empty() {
        return Ok(());
    }
    let mut rows = Vec::with_capacity(objects.len());
    for object in objects {
        rows.push((
            object["id"].as_str(),
            crate::types::epoch(object["version"].as_str().unwrap_or("0"))?,
            *object,
        ));
    }
    for chunk in rows.chunks(32) {
        let mut sql = sqlx::QueryBuilder::<sqlx::MySql>::new(
            "INSERT INTO retrieval_documents(object_id,space_id,version,body) ",
        );
        sql.push_values(chunk, |mut b, (id, version, object)| {
            b.push_bind(*id)
                .push_bind(space)
                .push_bind(*version)
                .push_bind(sqlx::types::Json(*object));
        });
        sql.push(
            " ON DUPLICATE KEY UPDATE body=IF(version<=VALUES(version),VALUES(body),body),version=GREATEST(version,VALUES(version)),indexed_at=UTC_TIMESTAMP(3)",
        );
        sql.build().execute(tx.connection()).await?;
    }
    Ok(())
}

fn can_prefilter_json_body(terms: &[String]) -> bool {
    !terms.iter().take(24).any(|term| {
        term.chars().any(|c| {
            matches!(c, '"' | '\\' | '/' | '：')
                || c.is_whitespace()
                || c.is_control()
                || !(c.is_ascii()
                    || ('\u{3000}'..='\u{9FFF}').contains(&c)
                    || ('\u{F900}'..='\u{FAFF}').contains(&c)
                    || ('\u{FF00}'..='\u{FFEF}').contains(&c))
        })
    })
}

// 区分大小写折叠字符（含 ASCII 与全角拉丁字母 Ａ..Ｚ / ａ..ｚ 等）：含折叠字符的词项
// 必须走 utf8mb4_0900_ai_ci，避免 utf8mb4_bin 漏召回全角/ASCII 大写原文。
fn has_case_folding(ch: char) -> bool {
    ch.to_uppercase().ne(std::iter::once(ch)) || ch.to_lowercase().ne(std::iter::once(ch))
}

// 仅从本 owner 的投影推导规范窗口，保留投影独有名称/别名；不跨读正式知识表。
// consumed 是本来源相关性结果中的原始位置，quota 在合并去重之前限制响应行数。
// 启用预滤时通过 LATERAL 派生表为每个对象至多拼接一次精简文本（对 query_example、含非空
// statements 或名称已命中的对象返回 NULL 无条件放行），再以外层纯 LOCATE（不调用 ICU
// REGEXP_LIKE，规避长文档 ERROR 3699）过滤后展开 JSON_TABLE，并保留 WITH entry_rows / FORCE INDEX 形态。
#[allow(clippy::too_many_arguments)]
pub async fn content_candidates_scoped_in_tx(
    tx: &mut AppTx<'_>,
    space: &str,
    query: &str,
    terms: &[String],
    scoring_terms: &[String],
    scope: &crate::search_scope::KnowledgeSearchScope,
    allowed: Option<&[String]>,
    quota: usize,
    consumed: usize,
    include_document_statements: bool,
) -> Result<Vec<Value>> {
    if quota == 0 || terms.is_empty() || allowed.is_some_and(|ids| ids.is_empty()) {
        return Ok(vec![]);
    }
    let query_terms: Vec<&String> = terms.iter().take(24).collect();
    let prefilter = can_prefilter_json_body(terms);
    let mut sql = sqlx::QueryBuilder::<sqlx::MySql>::new(if prefilter {
        "WITH entry_rows AS (SELECT /*+ NO_MERGE(h) NO_DERIVED_CONDITION_PUSHDOWN(h) */ "
    } else {
        "WITH entry_rows AS (SELECT "
    });
    sql.push(
        "r.object_id AS id,r.version, \
         CASE WHEN JSON_TYPE(JSON_EXTRACT(r.body,'$.name'))='STRING' \
              THEN JSON_UNQUOTE(JSON_EXTRACT(r.body,'$.name')) ELSE '' END AS name, \
         CASE WHEN JSON_TYPE(JSON_EXTRACT(r.body,'$.kind'))='STRING' \
              THEN JSON_UNQUOTE(JSON_EXTRACT(r.body,'$.kind')) ELSE '' END AS kind, \
         j.entry_id,j.path, \
         CASE WHEN JSON_UNQUOTE(JSON_EXTRACT(r.body,'$.kind'))='document' THEN j.sugg_stmts \
              WHEN JSON_TYPE(j.human_override)='OBJECT' THEN j.human_stmts \
              WHEN JSON_TYPE(j.sugg_val)='STRING' THEN j.sugg_stmts \
              ELSE j.src_stmts END AS statements, \
         CASE WHEN JSON_TYPE(j.label)='STRING' THEN JSON_UNQUOTE(j.label) ELSE '' END AS label, \
         COALESCE(JSON_UNQUOTE(j.eff_kind)='query_example',FALSE) AS is_query_example, \
         CASE WHEN JSON_TYPE(j.eff_q)='STRING' THEN JSON_UNQUOTE(j.eff_q) ELSE '' END AS question, \
         CASE WHEN JSON_TYPE(j.eff_params)='ARRAY' THEN j.eff_params ELSE JSON_ARRAY() END AS parameters, \
         JSON_UNQUOTE(j.eff_val) AS text \
         FROM retrieval_documents AS r FORCE INDEX(PRIMARY)",
    );
    if prefilter {
        sql.push(
            ", LATERAL (SELECT IF(\
               JSON_UNQUOTE(JSON_EXTRACT(r.body,'$.kind'))='query_example' \
               OR JSON_CONTAINS(COALESCE(JSON_EXTRACT(r.body,'$.entries[*].effective_structure.kind'),JSON_ARRAY()),'\"query_example\"') \
               OR JSON_EXTRACT(r.body,'$.entries[*].human_override.statements[0]') IS NOT NULL \
               OR JSON_EXTRACT(r.body,'$.entries[*].suggestion.statements[0]') IS NOT NULL \
               OR JSON_EXTRACT(r.body,'$.entries[*].source_facts.statements[0]') IS NOT NULL \
               OR INSTR(LOWER(COALESCE(JSON_UNQUOTE(JSON_EXTRACT(r.body,'$.name')),'')),",
        )
        .push_bind(query.to_lowercase())
        .push(
            ")>0, NULL, CONCAT(\
               COALESCE(JSON_UNQUOTE(JSON_EXTRACT(r.body,'$.name')),''),' ',\
               COALESCE(JSON_UNQUOTE(JSON_EXTRACT(r.body,'$.kind')),''),' ',\
               COALESCE(CAST(JSON_EXTRACT(r.body,'$.entries[*].label') AS CHAR CHARACTER SET utf8mb4),''),' ',\
               COALESCE(CAST(JSON_EXTRACT(r.body,'$.entries[*].effective_value') AS CHAR CHARACTER SET utf8mb4),''))\
             ) AS haystack) AS h",
        );
    }
    sql.push(
        ", JSON_TABLE(r.body,'$.entries[*]' COLUMNS(\
           entry_id JSON PATH '$.entry_id',\
           path JSON PATH '$.path',\
           label JSON PATH '$.label',\
           human_override JSON PATH '$.human_override',\
           sugg_val JSON PATH '$.suggestion.value',\
           sugg_stmts JSON PATH '$.suggestion.statements',\
           human_stmts JSON PATH '$.human_override.statements',\
           src_stmts JSON PATH '$.source_facts.statements',\
           eff_kind JSON PATH '$.effective_structure.kind',\
           eff_q JSON PATH '$.effective_structure.applicable_question',\
           eff_params JSON PATH '$.effective_structure.parameters',\
           eff_val JSON PATH '$.effective_value'\
         )) AS j \
         WHERE r.space_id=",
    );
    sql.push_bind(space)
        .push(" AND JSON_UNQUOTE(JSON_EXTRACT(r.body,'$.state'))='enabled' AND JSON_TYPE(j.eff_val)='STRING' AND BINARY COALESCE(JSON_UNQUOTE(j.path),'') NOT IN ('ddl','etl')");
    if let Some(ids) = allowed {
        sql.push(" AND r.object_id IN (");
        let mut keys = sql.separated(",");
        for id in ids {
            keys.push_bind(id);
        }
        sql.push(")");
    }
    if prefilter {
        sql.push(" AND (h.haystack IS NULL");
        for term in &query_terms {
            let collation = if term.chars().any(has_case_folding) {
                "utf8mb4_0900_ai_ci"
            } else {
                "utf8mb4_bin"
            };
            sql.push(" OR LOCATE(")
                .push_bind((*term).clone())
                .push(",h.haystack COLLATE ")
                .push(collation)
                .push(")>0");
        }
        sql.push(")");
    }
    scope.push_constraints(
        &mut sql,
        "r.object_id",
        "JSON_UNQUOTE(JSON_EXTRACT(r.body,'$.kind'))",
        "r.body",
    );
    sql.push(
        "), stmt_entries AS (SELECT /*+ NO_MERGE(entry_rows) */ entry_rows.* FROM entry_rows \
           WHERE entry_rows.statements IS NOT NULL AND JSON_TYPE(entry_rows.statements)='ARRAY' AND JSON_LENGTH(entry_rows.statements)>0",
    );
    if !include_document_statements {
        sql.push(" AND entry_rows.kind<>'document'");
    }
    sql.push(
        "), statement_rows AS (SELECT /*+ NO_MERGE(stmt_entries) */ stmt_entries.*,s.i,JSON_EXTRACT(s.value,'$.statement_id') AS statement_id, \
           CONCAT(JSON_UNQUOTE(JSON_EXTRACT(s.value,'$.text')), \
             IF(COALESCE(JSON_UNQUOTE(JSON_EXTRACT(s.value,'$.scope_text')),'')='', '', \
               CONCAT(CHAR(10 USING utf8mb4),JSON_UNQUOTE(JSON_EXTRACT(s.value,'$.scope_text'))))) AS statement_text \
           FROM stmt_entries,JSON_TABLE(CAST(COALESCE(stmt_entries.statements,JSON_ARRAY()) AS JSON),'$[*]' \
             COLUMNS(i FOR ORDINALITY,value JSON PATH '$')) s",
    );
    sql.push(
        "), \
         mapped_statements AS (SELECT statement_rows.*, \
           COALESCE(SUM(CHAR_LENGTH(statement_text)+2) OVER \
             (PARTITION BY id,entry_id,path ORDER BY i ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING),0) AS base, \
           SUM(CHAR_LENGTH(statement_text)) OVER (PARTITION BY id,entry_id,path) \
             +2*(COUNT(*) OVER (PARTITION BY id,entry_id,path)-1) AS rendered_chars FROM statement_rows), \
         mapping AS (SELECT id,entry_id,path,MIN(BINARY SUBSTRING(text,base+1,CHAR_LENGTH(statement_text))=BINARY statement_text \
           AND CHAR_LENGTH(text)=rendered_chars) AS aligned FROM mapped_statements GROUP BY id,entry_id,path), \
         entries AS (SELECT /*+ NO_MERGE(e) */ e.id,e.version,e.name,e.kind,e.entry_id,e.path,NULL AS statement_id,e.label,e.is_query_example,e.question,e.parameters, \
             CAST(e.text AS CHAR CHARACTER SET utf8mb4) AS text,0 AS entry_offset \
           FROM entry_rows e LEFT JOIN mapping m ON m.id=e.id AND m.entry_id=e.entry_id AND m.path=e.path \
           WHERE (e.kind='document' OR COALESCE(m.aligned,FALSE)=FALSE) \
           UNION ALL SELECT s.id,s.version,s.name,s.kind,s.entry_id,s.path,s.statement_id,s.label,s.is_query_example,s.question,s.parameters, \
             s.statement_text,IF(s.kind='document',0,s.base) AS entry_offset FROM mapped_statements s \
           JOIN mapping m ON m.id=s.id AND m.entry_id=s.entry_id AND m.path=s.path \
           WHERE s.kind='document' OR m.aligned=TRUE)",
    );
    crate::search_scope::push_lexical_entry_select(
        &mut sql,
        query,
        terms,
        include_document_statements,
    );
    let rows = sql.build().fetch_all(tx.connection()).await?;
    let entries = rows
        .iter()
        .map(crate::search_scope::decode_lexical_entry_row)
        .collect::<Result<Vec<_>>>()?;
    Ok(crate::search_scope::score_lexical_entry_windows(
        space,
        query,
        terms,
        scoring_terms,
        entries,
        quota,
        consumed,
    ))
}

// 原文来源在实际集合上的投影进度：按批推进applied_position，完成置complete。
// 集合身份含代次（collection_target为实际identity指纹），完成状态不只绑定配置名。
pub async fn record_source_projection_in_tx(
    tx: &mut AppTx<'_>,
    projection: &super::SourceProjection,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO retrieval_source_projections(source_kind,source_id,space_id,revision,collection_target,embedding_model,segmentation_version,applied_position,complete) \
         VALUES(?,?,?,?,?,?,?,?,?) \
         ON DUPLICATE KEY UPDATE revision=VALUES(revision),collection_target=VALUES(collection_target),embedding_model=VALUES(embedding_model),segmentation_version=VALUES(segmentation_version),applied_position=VALUES(applied_position),complete=VALUES(complete)",
    )
    .bind(&projection.source_kind)
    .bind(&projection.source_id)
    .bind(&projection.space_id)
    .bind(projection.revision)
    .bind(&projection.collection_target)
    .bind(&projection.embedding_model)
    .bind(projection.segmentation_version)
    .bind(projection.applied_position)
    .bind(u32::from(projection.complete))
    .execute(tx.connection())
    .await?;
    Ok(())
}

// 完成投影的 applied_position 是原文字符数；未完成投影只在已索引长正文后参与召回。
pub async fn long_platform_source_ids_in_tx(
    tx: &mut AppTx<'_>,
    space: &str,
) -> Result<std::collections::HashSet<String>> {
    let ids = sqlx::query_scalar(
        "SELECT source_id FROM retrieval_source_projections \
         WHERE space_id=? AND source_kind='platform' AND embedding_model=? \
           AND segmentation_version=? AND applied_position>100000",
    )
    .bind(space)
    .bind(&super::embedding::SPEC.version)
    .bind(super::source_segments::SEGMENTATION_VERSION_NUMBER)
    .fetch_all(tx.connection())
    .await?;
    Ok(ids.into_iter().collect())
}

// 指定来源集合的投影覆盖：用于检索覆盖/滞后判断，输入限定在本题允许范围内，
// 不做全库扫描。返回每个来源的当前修订投影是否完整覆盖到实际集合。
pub async fn source_projection_states_in_tx(
    tx: &mut AppTx<'_>,
    space: &str,
    sources: &[(String, String, u64)],
    target: &str,
) -> Result<Vec<bool>> {
    let mut states = Vec::with_capacity(sources.len());
    for chunk in sources.chunks(50) {
        let mut query = sqlx::QueryBuilder::<sqlx::MySql>::new(
            "SELECT source_kind,source_id,revision FROM retrieval_source_projections WHERE space_id=",
        );
        query
            .push_bind(space)
            .push(" AND collection_target=")
            .push_bind(target)
            .push(" AND embedding_model=")
            .push_bind(&super::embedding::SPEC.version)
            .push(" AND segmentation_version=")
            .push_bind(super::source_segments::SEGMENTATION_VERSION_NUMBER)
            .push(" AND complete=1 AND (source_kind,source_id,revision) IN (");
        for (index, (kind, id, revision)) in chunk.iter().enumerate() {
            if index > 0 {
                query.push(",");
            }
            query
                .push("(")
                .push_bind(kind)
                .push(",")
                .push_bind(id)
                .push(",")
                .push_bind(revision)
                .push(")");
        }
        query.push(")");
        let current: std::collections::HashSet<(String, String, u64)> = query
            .build_query_as()
            .fetch_all(tx.connection())
            .await?
            .into_iter()
            .collect();
        states.extend(chunk.iter().map(|source| current.contains(source)));
    }
    Ok(states)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn prefilter_classifies_fullwidth_and_ascii_case_folding() {
        assert!(has_case_folding('ａ'));
        assert!(has_case_folding('Ａ'));
        assert!(has_case_folding('a'));
        assert!(!has_case_folding('唤'));
        assert!(can_prefilter_json_body(&["ａ级".into()]));
    }

    #[tokio::test]
    async fn content_candidates_handles_fullwidth_case_folding_and_long_24_term_docs() {
        let Ok(url) = std::env::var("DATA_AGENT_DATABASE_URL") else {
            return;
        };
        assert!(url.contains("/data_agent_test_") || url.contains("/data_agent_trial_"));
        let pool = crate::persistence::connect(&url).await.unwrap();
        let space = "prefilter-reg-retrieval";
        let long_text = format!(
            "{}销售目标命中词",
            "销售金额销售毛利销售渠道销售订单销售门店销售统计销售口径说明".repeat(2000)
        );
        let fw_body = json!({"id":"ret-fw","kind":"document","name":"门店口径","version":"1","state":"enabled",
            "entries":[{"entry_id":"e1","path":"body","label":"分级","effective_value":"测试Ａ级门店规则",
                "source_facts":{"complete":true,"value":"测试Ａ级门店规则"},"suggestion":{},"human_override":null,"review_state":"confirmed"}],
            "related_ids":[],"source_id":null,"source_version":"0","updated_by":"test"});
        let big_body = json!({"id":"ret-big","kind":"document","name":"超长规则","version":"1","state":"enabled",
            "entries":[{"entry_id":"e1","path":"body","label":"长文","effective_value":long_text,
                "source_facts":{"complete":true,"value":""},"suggestion":{},"human_override":null,"review_state":"confirmed"}],
            "related_ids":[],"source_id":null,"source_version":"0","updated_by":"test"});
        let mut tx = AppTx::begin(&pool).await.unwrap();
        sqlx::query("DELETE FROM retrieval_documents WHERE space_id=?")
            .bind(space)
            .execute(tx.connection())
            .await
            .unwrap();
        index_batch_in_tx(&mut tx, space, &[&fw_body, &big_body])
            .await
            .unwrap();
        let scope = crate::search_scope::KnowledgeSearchScope::default();
        let fw_terms = vec!["ａ级".to_string()];
        let fw_hits = content_candidates_scoped_in_tx(
            &mut tx, space, "Ａ级", &fw_terms, &fw_terms, &scope, None, 10, 0, true,
        )
        .await
        .unwrap();
        assert!(
            fw_hits.iter().any(|item| item["id"] == "ret-fw"),
            "retrieval_documents 全角大写对象应命中单 term 预滤: {fw_hits:?}"
        );
        let mut terms_24: Vec<String> = (0..23).map(|i| format!("销售无匹配{i}")).collect();
        terms_24.push("销售目标命中词".to_string());
        let big_hits = content_candidates_scoped_in_tx(
            &mut tx,
            space,
            "销售目标命中词",
            &terms_24,
            &terms_24,
            &scope,
            None,
            10,
            0,
            true,
        )
        .await
        .unwrap();
        assert!(
            big_hits.iter().any(|item| item["id"] == "ret-big"),
            "retrieval_documents 超长文档 24 词项检索应正常命中: {big_hits:?}"
        );
        drop(tx);
    }
}
