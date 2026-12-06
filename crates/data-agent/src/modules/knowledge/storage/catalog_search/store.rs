use super::*;

/// 管理目录分页过滤条件；由组合层解析 M01 权限范围后传入，SQL 先过滤再 LIMIT。
pub struct DirectoryPageQuery<'a> {
    pub after: Option<&'a str>,
    pub name: Option<&'a str>,
    pub state: Option<&'a str>,
    pub maintained_ids: Option<&'a [String]>,
    pub grouped: bool,
    pub disabled_documents: DisabledDocumentAccess<'a>,
}

pub async fn directory_page_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    query: DirectoryPageQuery<'_>,
) -> Result<(Vec<Value>, Option<String>)> {
    let ids = query.maintained_ids.map(|ids| json!(ids).to_string());
    let mut sql = sqlx::QueryBuilder::<sqlx::MySql>::new(
        "SELECT k.body FROM knowledge_objects k FORCE INDEX(PRIMARY) WHERE k.space_id=",
    );
    sql.push_bind(&ctx.space_id).push(" AND k.state<>'deleted'");
    if let Some(state) = query.state {
        sql.push(" AND k.state=").push_bind(state);
    }
    if let Some(after) = query.after {
        sql.push(" AND k.id>").push_bind(after);
    }
    if let Some(name) = query.name {
        sql.push(" AND INSTR(LOWER(k.name),LOWER(")
            .push_bind(name)
            .push("))>0");
    }
    if let Some(ids) = ids {
        sql.push(" AND JSON_CONTAINS(CAST(")
            .push_bind(ids)
            .push(" AS JSON),JSON_QUOTE(k.id))");
    }
    if query.grouped {
        sql.push(" AND k.kind NOT IN ('field','relationship')");
    }
    push_table_access(&mut sql, ctx);
    push_disabled_document_access(&mut sql, query.disabled_documents);
    let rows = sql
        .push(" ORDER BY k.id LIMIT 101")
        .build()
        .fetch_all(tx.connection())
        .await?;
    let next = if rows.len() > 100 {
        rows.get(99)
            .and_then(|r| body(r)["id"].as_str().map(str::to_owned))
    } else {
        None
    };
    Ok((rows.iter().take(100).map(body).collect(), next))
}

pub async fn page_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    after: Option<&str>,
    related: Option<&str>,
    disabled_documents: DisabledDocumentAccess<'_>,
) -> Result<(Vec<Value>, Option<String>)> {
    let mut sql = sqlx::QueryBuilder::<sqlx::MySql>::new(
        "SELECT k.body FROM knowledge_objects k FORCE INDEX(PRIMARY) WHERE k.space_id=",
    );
    sql.push_bind(&ctx.space_id).push(" AND k.state<>'deleted'");
    if let Some(after) = after {
        sql.push(" AND k.id>").push_bind(after);
    }
    if let Some(related) = related {
        sql.push(" AND JSON_CONTAINS(JSON_EXTRACT(k.body,'$.related_ids'),JSON_QUOTE(")
            .push_bind(related)
            .push("))");
    }
    push_table_access(&mut sql, ctx);
    push_disabled_document_access(&mut sql, disabled_documents);
    let rows = sql
        .push(" ORDER BY k.id LIMIT 101")
        .build()
        .fetch_all(tx.connection())
        .await?;
    let next = if rows.len() > 100 {
        rows.get(99)
            .map(|r| body(r)["id"].as_str().unwrap_or("").to_owned())
    } else {
        None
    };
    Ok((rows.iter().take(100).map(body).collect(), next))
}
// 索引积压时从当前正式正文查候选，精确名称优先且每次回源有界。
pub async fn matching_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    query: &str,
    terms: &[String],
) -> Result<Vec<Value>> {
    matching_scoped_in_tx(
        tx,
        ctx,
        query,
        terms,
        &crate::search_scope::KnowledgeSearchScope::default(),
        None,
        1000,
    )
    .await
}

// allowed是来源门换算的可交付对象id集（05切片3）：Some空集即范围内无可召回记录，
// 直接零候选；None表示无门。quota是请求前从共享候选预算分配的上限，SQL按它
// 截断（05接续：不先接收超额响应再裁）。
pub async fn matching_scoped_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    query: &str,
    terms: &[String],
    scope: &crate::search_scope::KnowledgeSearchScope,
    allowed: Option<&[String]>,
    quota: usize,
) -> Result<Vec<Value>> {
    if terms.is_empty() {
        return Ok(vec![]);
    }
    if let Some(ids) = allowed
        && ids.is_empty()
    {
        return Ok(vec![]);
    }
    // 05接续：当前对象SQL候选先相关性（名称含整句、名称词命中、正文词命中）后
    // 稳定ID排序，最后按额度截断——禁止按ID先截断把末尾多词强项丢掉。评分含义
    // 与索引投影通道统一：词命中=查询词项在可检索文本（含JSON里的名称）出现，
    // 名称词命中单独一维（名称是比正文更强的相关信号），返回匹配信息与分数供
    // 组合层按记录身份合并成同一条后备词法路。
    let lowered = query.to_lowercase();
    let mut sql = sqlx::QueryBuilder::<sqlx::MySql>::new("SELECT k.id,CAST((INSTR(LOWER(k.name),");
    sql.push_bind(lowered.clone())
        .push(")>0) AS SIGNED) AS name_hit,CAST(SUM(");
    // 每个比较括号包裹：MySQL的+优先级高于>，裸写A>0+B>0会解析成链式比较。
    let mut name_scoring = sql.separated(" + ");
    for token in terms.iter().take(24) {
        name_scoring
            .push("(INSTR(LOWER(k.name),")
            .push_bind_unseparated(token)
            .push_unseparated(")>0)");
    }
    sql.push(") AS SIGNED) AS name_term_hits,CAST(SUM(");
    let mut scoring = sql.separated(" + ");
    for token in terms.iter().take(24) {
        scoring
            .push("(INSTR(LOWER(CAST(k.body AS CHAR)),")
            .push_bind_unseparated(token)
            .push_unseparated(")>0)");
    }
    sql.push(") AS SIGNED) AS term_hits FROM knowledge_objects AS k FORCE INDEX(PRIMARY) WHERE k.space_id=")
        .push_bind(&ctx.space_id)
        .push(" AND k.state='enabled' AND (INSTR(LOWER(k.name),")
        .push_bind(lowered)
        // separated首推不加分隔符，名称命中后显式接OR再进词项列表。
        .push(")>0 OR ");
    let mut parts = sql.separated(" OR ");
    // 组合层传入与索引通道相同的去重分布词项；此处仅保持SQL绑定数量上限。
    for token in terms.iter().take(24) {
        parts
            .push("INSTR(LOWER(CAST(k.body AS CHAR)),")
            .push_bind_unseparated(token)
            .push_unseparated(")>0");
    }
    sql.push(")");
    if let Some(ids) = allowed {
        sql.push(" AND k.id IN (");
        // 多id集必须以逗号分隔绑定；首个绑定前不加分隔符。
        let mut keys = sql.separated(",");
        for id in ids {
            keys.push_bind(id.clone());
        }
        sql.push(")");
    }
    scope.push_constraints(&mut sql, "k.id", "k.kind", "k.body");
    sql.push(
        " GROUP BY k.id ORDER BY name_hit DESC,name_term_hits DESC,term_hits DESC,k.id LIMIT ",
    );
    sql.push_bind(quota as i64);
    let rows: Vec<(String, i64, i64, i64)> = sql
        .build_query_as::<(String, i64, i64, i64)>()
        .fetch_all(tx.connection())
        .await?;
    Ok(rows
        .into_iter()
        .map(|(id, name_hit, name_term_hits, term_hits)| {
            json!({"id":id,"name_hit":name_hit!=0,"name_term_hits":name_term_hits,"term_hits":term_hits})
        })
        .collect())
}

// 仅当全部查询词项不含 JSON 转义字符、全角冒号或特殊 Unicode 时启用对象级无损预滤，
// 在展开 JSON_TABLE 前先筛除完全不含命中词的对象，保证与全量展开 100% 同结果。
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

// 在 owner 内展开与 KNOWLEDGE_PROJECTION 相同的窗口；query 只参与评分。
// consumed 是本来源排序结果中已消费的原始行数，不能用跨来源去重后的数量推进。
// 启用预滤时通过 LATERAL 派生表为每个对象至多拼接一次精简文本（名称、类型、条目标签与有效正文，
// 对 query_example、含非空 statements 或名称已命中的对象返回 NULL 无条件放行），
// 再以外层纯 LOCATE（不调用 ICU REGEXP_LIKE，规避长文档 ERROR 3699）过滤后展开 JSON_TABLE，
// 保证与全量展开 100% 同结果并保留 WITH entry_rows / FORCE INDEX 查询形态。
#[allow(clippy::too_many_arguments)]
pub async fn matching_content_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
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
        "k.id,k.version,k.name,k.kind, \
         j.entry_id,j.path, \
         CASE WHEN k.kind='document' THEN j.sugg_stmts \
              WHEN JSON_TYPE(j.human_override)='OBJECT' THEN j.human_stmts \
              WHEN JSON_TYPE(j.sugg_val)='STRING' THEN j.sugg_stmts \
              ELSE j.src_stmts END AS statements, \
         CASE WHEN JSON_TYPE(j.label)='STRING' THEN JSON_UNQUOTE(j.label) ELSE '' END AS label, \
         COALESCE(JSON_UNQUOTE(j.eff_kind)='query_example',FALSE) AS is_query_example, \
         CASE WHEN JSON_TYPE(j.eff_q)='STRING' THEN JSON_UNQUOTE(j.eff_q) ELSE '' END AS question, \
         CASE WHEN JSON_TYPE(j.eff_params)='ARRAY' THEN j.eff_params ELSE JSON_ARRAY() END AS parameters, \
         JSON_UNQUOTE(j.eff_val) AS text \
         FROM knowledge_objects AS k FORCE INDEX(PRIMARY)",
    );
    if prefilter {
        sql.push(
            ", LATERAL (SELECT IF(\
               k.kind='query_example' \
               OR JSON_CONTAINS(COALESCE(JSON_EXTRACT(k.body,'$.entries[*].effective_structure.kind'),JSON_ARRAY()),'\"query_example\"') \
               OR JSON_EXTRACT(k.body,'$.entries[*].human_override.statements[0]') IS NOT NULL \
               OR JSON_EXTRACT(k.body,'$.entries[*].suggestion.statements[0]') IS NOT NULL \
               OR JSON_EXTRACT(k.body,'$.entries[*].source_facts.statements[0]') IS NOT NULL \
               OR INSTR(LOWER(k.name),",
        )
        .push_bind(query.to_lowercase())
        .push(
            ")>0, NULL, CONCAT(k.name,' ',k.kind,' ',\
               COALESCE(CAST(JSON_EXTRACT(k.body,'$.entries[*].label') AS CHAR CHARACTER SET utf8mb4),''),' ',\
               COALESCE(CAST(JSON_EXTRACT(k.body,'$.entries[*].effective_value') AS CHAR CHARACTER SET utf8mb4),''))\
             ) AS haystack) AS h",
        );
    }
    sql.push(
        ", JSON_TABLE(k.body,'$.entries[*]' COLUMNS(\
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
         WHERE k.space_id=",
    );
    sql.push_bind(&ctx.space_id)
        .push(" AND k.state='enabled' AND JSON_TYPE(j.eff_val)='STRING' AND BINARY COALESCE(JSON_UNQUOTE(j.path),'') NOT IN ('ddl','etl')");
    if let Some(ids) = allowed {
        sql.push(" AND k.id IN (");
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
    scope.push_constraints(&mut sql, "k.id", "k.kind", "k.body");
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
        &ctx.space_id,
        query,
        terms,
        scoring_terms,
        entries,
        quota,
        consumed,
    ))
}

// 空间内全部当前有效对象的(id,version)清单：来源门换算允许记录集用，只取元信息
// 不装配正文；贡献根闭包按当前代判定（05切片3）。
pub async fn current_enabled_heads_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
) -> Result<Vec<(String, u64)>> {
    let rows = sqlx::query(
        "SELECT id,version FROM knowledge_objects WHERE space_id=? AND state='enabled' ORDER BY id",
    )
    .bind(&ctx.space_id)
    .fetch_all(tx.connection())
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| (row.get("id"), row.get("version")))
        .collect())
}

// 原文索引仅补登独立非空文档；来源派生章节由平台来源保留正文，不能重复当独立文档。
pub async fn independent_document_heads_in_tx(
    tx: &mut AppTx<'_>,
    space: &str,
) -> Result<Vec<(String, u64)>> {
    Ok(sqlx::query_as::<_, (String, u64)>(
        "SELECT DISTINCT k.id,k.version FROM knowledge_objects k, \
         JSON_TABLE(k.body,'$.entries[*]' COLUMNS(e JSON PATH '$')) j WHERE k.space_id=? \
         AND k.kind='document' AND k.state='enabled' AND k.source_id IS NULL \
         AND JSON_UNQUOTE(JSON_EXTRACT(j.e,'$.entry_id'))='body' \
         AND JSON_TYPE(JSON_EXTRACT(j.e,'$.effective_value'))='STRING' \
         AND CHAR_LENGTH(TRIM(JSON_UNQUOTE(JSON_EXTRACT(j.e,'$.effective_value'))))>0 ORDER BY k.id",
    )
    .bind(space)
    .fetch_all(tx.connection())
    .await?)
}

// 旧作业接续只核指定候选，不为每轮生产轮询扫描空间内全部文档。
pub async fn independent_document_candidate_in_tx(
    tx: &mut AppTx<'_>,
    space: &str,
    document: &str,
    revision: u64,
) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM knowledge_objects k, \
         JSON_TABLE(k.body,'$.entries[*]' COLUMNS(e JSON PATH '$')) j \
         WHERE k.id=? AND k.space_id=? AND k.version=? AND k.kind='document' \
         AND k.state='enabled' AND k.source_id IS NULL \
         AND JSON_UNQUOTE(JSON_EXTRACT(j.e,'$.entry_id'))='body' \
         AND JSON_TYPE(JSON_EXTRACT(j.e,'$.effective_value'))='STRING' \
         AND CHAR_LENGTH(TRIM(JSON_UNQUOTE(JSON_EXTRACT(j.e,'$.effective_value'))))>0)",
    )
    .bind(document)
    .bind(space)
    .bind(revision)
    .fetch_one(tx.connection())
    .await?)
}

// 在同一查询中返回可检索的对象及其原文身份，不加载正文。
#[derive(sqlx::FromRow)]
pub struct SearchHead {
    pub id: String,
    pub version: u64,
    pub kind: String,
    pub source_id: Option<String>,
    pub table_id: Option<String>,
}
pub async fn scoped_enabled_heads_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    scope: &crate::search_scope::KnowledgeSearchScope,
) -> Result<Vec<SearchHead>> {
    let mut sql =
        sqlx::QueryBuilder::<sqlx::MySql>::new("SELECT k.id,k.version,k.kind,k.source_id,");
    sql.push(DIRECT_TABLE_ID)
        .push(" FROM knowledge_objects k WHERE k.space_id=");
    sql.push_bind(&ctx.space_id).push(" AND k.state='enabled'");
    scope.push_constraints(&mut sql, "k.id", "k.kind", "k.body");
    push_table_access(&mut sql, ctx);
    sql.push(" ORDER BY k.id");
    Ok(sql.build_query_as().fetch_all(tx.connection()).await?)
}

pub async fn enabled_tables_by_name_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    names: &[String],
) -> Result<Vec<(String, SearchHead)>> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let mut tables = Vec::new();
    for chunk in names.chunks(100) {
        let mut sql = sqlx::QueryBuilder::<sqlx::MySql>::new(
            "SELECT LOWER(k.name) AS sql_name,k.id,k.version,k.kind,k.source_id,",
        );
        sql.push(DIRECT_TABLE_ID)
            .push(" FROM knowledge_objects k WHERE k.space_id=");
        sql.push_bind(&ctx.space_id)
            .push(" AND k.state='enabled' AND k.kind='table' AND LOWER(k.name) IN (");
        let mut items = sql.separated(",");
        for name in chunk {
            items.push_bind(name.to_ascii_lowercase());
        }
        sql.push(")");
        push_table_access(&mut sql, ctx);
        sql.push(" ORDER BY k.id");
        for row in sql.build().fetch_all(tx.connection()).await? {
            tables.push((
                row.get::<String, _>("sql_name"),
                SearchHead {
                    id: row.get("id"),
                    version: row.get("version"),
                    kind: row.get("kind"),
                    source_id: row.get("source_id"),
                    table_id: row.get("table_id"),
                },
            ));
        }
    }
    Ok(tables)
}

// 身份目录只按可读名称/标识选当前头；不检索正文，也不把hints当权限或硬过滤。
// 返回顺序与id keyset一致，调用方额外取一项判断续页并按实际交付位置推进。
pub async fn identity_candidate_ids_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    terms: &[&str],
    kinds: &[&str],
    after: Option<&str>,
    limit: usize,
) -> Result<Vec<String>> {
    let mut sql = sqlx::QueryBuilder::<sqlx::MySql>::new(
        "SELECT k.id FROM knowledge_objects k WHERE k.space_id=",
    );
    sql.push_bind(&ctx.space_id).push(" AND state='enabled'");
    if let Some(after) = after {
        sql.push(" AND id>").push_bind(after);
    }
    if !kinds.is_empty() {
        sql.push(" AND kind IN (");
        let mut values = sql.separated(",");
        for kind in kinds {
            values.push_bind(*kind);
        }
        sql.push(")");
    }
    if terms != ["*"] {
        sql.push(" AND (");
        for (index, term) in terms.iter().enumerate() {
            if index > 0 {
                sql.push(" OR ");
            }
            sql.push("(INSTR(LOWER(name),LOWER(")
                .push_bind(*term)
                .push("))>0 OR INSTR(LOWER(id),LOWER(")
                .push_bind(*term)
                .push("))>0 OR INSTR(LOWER(source_id),LOWER(")
                .push_bind(*term)
                .push("))>0 OR (kind='document' AND CONCAT('document-',id)=")
                .push_bind(*term)
                .push("))");
        }
        sql.push(")");
    }
    push_table_access(&mut sql, ctx);
    sql.push(" ORDER BY k.id LIMIT ")
        .push_bind(limit.min(31) as u32);
    Ok(sql.build_query_scalar().fetch_all(tx.connection()).await?)
}

// 候选按≤50分批只下行元信息与软排序匹配数；域/关联复用已发布范围规则，
// 在owner内计算布尔匹配，不为排序装配候选正文，也不把提示写进WHERE过滤候选。
pub(crate) fn push_workspace_dependency_heads(
    sql: &mut sqlx::QueryBuilder<sqlx::MySql>,
    ctx: &AccessContext,
    checkpoint_objects: &std::collections::HashSet<&str>,
    workspace: bool,
) {
    sql.push("workspace_dependency_ids AS (");
    if workspace {
        sql.push("SELECT /*+ NO_MERGE(w) */ ref.object_id FROM workspace_assets w,
        JSON_TABLE(CAST(w.body AS JSON),'$.dependencies[*]' COLUMNS(object_id VARCHAR(64) PATH '$.object_id')) ref UNION DISTINCT ");
    }
    sql.push("SELECT ref.object_id FROM checkpoint_asset_heads a,
        JSON_TABLE(CAST(a.dependencies AS JSON),'$[*]' COLUMNS(object_id VARCHAR(64) PATH '$.object_id')) ref
        UNION DISTINCT SELECT object_id FROM JSON_TABLE(CAST(")
        .push_bind(sqlx::types::Json(checkpoint_objects))
        .push(" AS JSON),'$[*]' COLUMNS(object_id VARCHAR(64) PATH '$')) checkpoint_ids
    ), workspace_dependency_heads AS (
        SELECT k.id,k.version,k.kind,k.source_id,").push(DIRECT_TABLE_ID)
        .push(" FROM workspace_dependency_ids d JOIN knowledge_objects k ON k.id=d.object_id WHERE k.space_id=")
        .push_bind(&ctx.space_id).push(" AND k.state='enabled'");
    push_table_access(sql, ctx);
    sql.push(")");
}

pub async fn candidate_meta_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    ids: &[String],
    hints: Option<&crate::contracts::generated::Hints>,
) -> Result<Vec<Value>> {
    let mut values = Vec::new();
    for chunk in ids.chunks(200) {
        let mut query = sqlx::QueryBuilder::<sqlx::MySql>::new(
            "SELECT k.id,k.name,k.version,k.state,k.kind,k.source_id,k.source_version,",
        );
        query.push(DIRECT_TABLE_ID).push(",(0");
        if let Some(hints) = hints {
            if let Some(domain) = &hints.business_domain {
                query.push("+EXISTS(SELECT 1 WHERE TRUE");
                crate::search_scope::KnowledgeSearchScope {
                    domain: Some(domain.clone()),
                    ..Default::default()
                }
                .push_constraints(&mut query, "k.id", "k.kind", "k.body");
                query.push(")");
            }
            if let Some(anchors) = hints
                .related_object_ids
                .as_ref()
                .filter(|ids| !ids.is_empty())
            {
                query.push("+(");
                for (index, anchor) in anchors.iter().enumerate() {
                    if index > 0 {
                        query.push(" OR ");
                    }
                    query.push("EXISTS(SELECT 1 WHERE TRUE");
                    crate::search_scope::KnowledgeSearchScope {
                        anchor: Some(anchor.clone()),
                        ..Default::default()
                    }
                    .push_constraints(&mut query, "k.id", "k.kind", "k.body");
                    query.push(")");
                }
                query.push(")");
            }
        }
        query.push(") AS hint_match FROM knowledge_objects k WHERE k.space_id=");
        query.push_bind(&ctx.space_id).push(" AND k.id IN (");
        let mut keys = query.separated(",");
        for id in chunk {
            keys.push_bind(id);
        }
        query.push(")");
        push_table_access(&mut query, ctx);
        for row in query.build().fetch_all(tx.connection()).await? {
            let source_id: Option<String> = row.get("source_id");
            values.push(json!({
                "id":row.get::<String,_>("id"),
                "name":row.get::<String,_>("name"),
                "version":row.get::<u64,_>("version").to_string(),
                "state":row.get::<String,_>("state"),
                "kind":row.get::<String,_>("kind"),
                "source_id":source_id,
                "table_id":row.get::<Option<String>,_>("table_id"),
                "source_version":row.get::<u64,_>("source_version"),
                "hint_match":row.get::<i64,_>("hint_match"),
            }));
        }
    }
    Ok(values)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefilter_classifies_fullwidth_and_ascii_case_folding() {
        assert!(has_case_folding('a'));
        assert!(has_case_folding('Z'));
        assert!(has_case_folding('ａ'));
        assert!(has_case_folding('Ａ'));
        assert!(!has_case_folding('唤'));
        assert!(!has_case_folding('9'));
        assert!(!has_case_folding('%'));
        assert!(can_prefilter_json_body(&["ａ级".into(), "唤醒".into()]));
        assert!(!can_prefilter_json_body(&["bad\"quote".into()]));
    }

    #[tokio::test]
    async fn matching_content_handles_fullwidth_case_folding_and_long_24_term_docs() {
        let Ok(url) = std::env::var("DATA_AGENT_DATABASE_URL") else {
            return;
        };
        assert!(url.contains("/data_agent_test_") || url.contains("/data_agent_trial_"));
        let pool = crate::persistence::connect(&url).await.unwrap();
        let space = "prefilter-reg-knowledge";
        let ctx = AccessContext {
            user_id: "alice".into(),
            space_id: space.into(),
            request_id: "prefilter-reg".into(),
            table_access: None,
        };
        let long_text = format!(
            "{}销售目标命中词",
            "销售金额销售毛利销售渠道销售订单销售门店销售统计销售口径说明".repeat(2000)
        );
        let fw_body = json!({"id":"reg-fw","kind":"document","name":"门店口径","version":"1","state":"enabled",
            "entries":[{"entry_id":"e1","path":"body","label":"分级","effective_value":"测试Ａ级门店规则",
                "source_facts":{"complete":true,"value":"测试Ａ级门店规则"},"suggestion":{},"human_override":null,"review_state":"confirmed"}],
            "related_ids":[],"source_id":null,"source_version":"0","updated_by":"test"});
        let big_body = json!({"id":"reg-big","kind":"document","name":"超长规则","version":"1","state":"enabled",
            "entries":[{"entry_id":"e1","path":"body","label":"长文","effective_value":long_text,
                "source_facts":{"complete":true,"value":""},"suggestion":{},"human_override":null,"review_state":"confirmed"}],
            "related_ids":[],"source_id":null,"source_version":"0","updated_by":"test"});
        let mut tx = AppTx::begin(&pool).await.unwrap();
        sqlx::query("DELETE FROM knowledge_objects WHERE space_id=?")
            .bind(space)
            .execute(tx.connection())
            .await
            .unwrap();
        for (id, name, body) in [
            ("reg-fw", "门店口径", fw_body),
            ("reg-big", "超长规则", big_body),
        ] {
            sqlx::query(
                "INSERT INTO knowledge_objects(id,space_id,kind,name,version,state,body,source_id,source_version,updated_by) \
                 VALUES(?,?,'document',?,1,'enabled',?,NULL,0,'test')",
            )
            .bind(id)
            .bind(space)
            .bind(name)
            .bind(sqlx::types::Json(body))
            .execute(tx.connection())
            .await
            .unwrap();
        }
        let scope = crate::search_scope::KnowledgeSearchScope::default();
        // 回归1：全角大写 Ａ级门店 必须被单 term 小写 ａ级 召回。
        let fw_terms = vec!["ａ级".to_string()];
        let fw_hits = matching_content_in_tx(
            &mut tx, &ctx, "Ａ级", &fw_terms, &fw_terms, &scope, None, 10, 0, true,
        )
        .await
        .unwrap();
        assert!(
            fw_hits.iter().any(|item| item["id"] == "reg-fw"),
            "全角大写对象应命中单 term 预滤: {fw_hits:?}"
        );
        // 回归2：60,000+ 字符文档配 24 个共享前缀词项不得触发 MySQL ERROR 3699 且正确命中。
        let mut terms_24: Vec<String> = (0..23).map(|i| format!("销售无匹配{i}")).collect();
        terms_24.push("销售目标命中词".to_string());
        let big_hits = matching_content_in_tx(
            &mut tx,
            &ctx,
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
            big_hits.iter().any(|item| item["id"] == "reg-big"),
            "超长文档 24 词项检索应正常命中: {big_hits:?}"
        );
        drop(tx);
    }
}
