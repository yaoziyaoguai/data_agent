use crate::types::{
    Error, KNOWLEDGE_PROJECTION, KNOWLEDGE_STRIDE, KNOWLEDGE_WINDOW, Result, knowledge_record_id,
};
use serde_json::{Value, json};
use sqlx::{MySql, QueryBuilder};
use std::cmp::Reverse;

// 词法后备共用的条目快照与窗口评分：MySQL 先按对象/条目预过滤，Rust 以 O(N) 步长切片并保持完全一致的相关性排序。
pub struct LexicalEntryRow {
    pub id: String,
    pub version: u64,
    pub name: String,
    pub kind: String,
    pub entry_id: Option<Value>,
    pub path: Option<Value>,
    pub statement_id: Option<Value>,
    pub label: String,
    pub is_query_example: bool,
    pub question: String,
    pub parameters: Value,
    pub text: String,
    pub entry_offset: usize,
}

// 为 entries CTE 追加无损预过滤，单次 LOWER 后过滤未命中长文档；查询含全角冒号时跳过正文预滤以免跨界漏召回。
pub fn push_lexical_entry_select(
    sql: &mut QueryBuilder<MySql>,
    query: &str,
    terms: &[String],
    include_document_statements: bool,
) {
    let query_terms: Vec<&String> = terms.iter().take(24).collect();
    let head_chars = query_terms
        .iter()
        .map(|term| term.chars().count())
        .max()
        .unwrap_or(0)
        .max(1);
    let can_prefilter = !query_terms.iter().any(|term| term.contains('：'));
    sql.push(
        " SELECT id,version,name,kind,entry_id,path,statement_id,label,is_query_example,question,parameters,text,entry_offset \
          FROM (SELECT /*+ NO_MERGE(entries) */ id,version,name,kind,entry_id,path,statement_id,label,is_query_example,question,parameters,text,CAST(entry_offset AS UNSIGNED) AS entry_offset, \
            LOWER(name) AS lower_name, \
            LOWER(CONCAT(name,' ',kind,'  ',label,'：',LEFT(text,",
    )
    .push(head_chars as u64)
    .push(
        "))) AS prefix_head_lower, \
            LOWER(text) AS text_lower \
          FROM entries WHERE CHAR_LENGTH(text)>0 AND (kind<>'document' OR ",
    )
    .push(if include_document_statements {
        "TRUE"
    } else {
        "statement_id IS NULL"
    })
    .push(")) AS prepared");
    if !can_prefilter {
        return;
    }
    sql.push(" WHERE (is_query_example OR INSTR(lower_name,")
        .push_bind(query.to_lowercase())
        .push(")>0");
    for term in &query_terms {
        sql.push(" OR INSTR(prefix_head_lower,")
            .push_bind((*term).clone())
            .push(")>0 OR INSTR(text_lower,")
            .push_bind((*term).clone())
            .push(")>0");
    }
    sql.push(")");
}

pub fn decode_lexical_entry_row(row: &sqlx::mysql::MySqlRow) -> Result<LexicalEntryRow> {
    use sqlx::Row;
    Ok(LexicalEntryRow {
        id: row.try_get("id")?,
        version: row.try_get("version")?,
        name: row.try_get("name")?,
        kind: row.try_get("kind")?,
        entry_id: row
            .try_get::<Option<sqlx::types::Json<Value>>, _>("entry_id")?
            .map(|value| value.0),
        path: row
            .try_get::<Option<sqlx::types::Json<Value>>, _>("path")?
            .map(|value| value.0),
        statement_id: row
            .try_get::<Option<sqlx::types::Json<Value>>, _>("statement_id")?
            .map(|value| value.0),
        label: row.try_get("label")?,
        is_query_example: row.try_get::<i64, _>("is_query_example")? != 0,
        question: row.try_get("question")?,
        parameters: row.try_get::<sqlx::types::Json<Value>, _>("parameters")?.0,
        text: row.try_get("text")?,
        entry_offset: row.try_get::<u64, _>("entry_offset")? as usize,
    })
}

fn json_sort_key(value: &Option<Value>) -> Option<String> {
    value.as_ref().map(|v| match v.as_str() {
        Some(s) => s.to_owned(),
        None => v.to_string(),
    })
}

pub fn score_lexical_entry_windows(
    space: &str,
    query: &str,
    terms: &[String],
    scoring_terms: &[String],
    rows: Vec<LexicalEntryRow>,
    quota: usize,
    consumed: usize,
) -> Vec<Value> {
    let lowered_query = query.to_lowercase();
    let query_terms: Vec<&str> = terms.iter().take(24).map(String::as_str).collect();
    let score_base = scoring_terms.len() as i64 + 1;

    struct ScoredWindow {
        id: String,
        version: String,
        kind: String,
        entry_id: Option<Value>,
        path: Option<Value>,
        statement_id: Option<Value>,
        char_offset: usize,
        statement_offset: usize,
        char_length: usize,
        name_hit: bool,
        name_term_hits: i64,
        term_hits: i64,
    }

    let mut scored = Vec::new();
    for row in rows {
        if row.text.is_empty() {
            continue;
        }
        let lower_name = row.name.to_lowercase();
        let name_hit = lower_name.contains(&lowered_query);
        let name_term_hits = scoring_terms
            .iter()
            .filter(|term| lower_name.contains(term.as_str()))
            .count() as i64;
        let prefix_lower = format!(
            "{} {} {} {}：",
            row.name,
            row.kind,
            if row.is_query_example {
                format!("适用问题：{}；参数：", row.question)
            } else {
                String::new()
            },
            row.label,
        )
        .to_lowercase();
        let param_texts: Vec<String> = if row.is_query_example {
            row.parameters
                .as_array()
                .into_iter()
                .flatten()
                .map(|param| {
                    format!(
                        "{} {} {}",
                        param.get("name").and_then(Value::as_str).unwrap_or(""),
                        param.get("type").and_then(Value::as_str).unwrap_or(""),
                        param
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or(""),
                    )
                    .to_lowercase()
                })
                .collect()
        } else {
            Vec::new()
        };
        let param_hit_for =
            |term: &str| row.is_query_example && param_texts.iter().any(|text| text.contains(term));
        let chars: Vec<char> = row.text.chars().collect();
        let version = row.version.to_string();
        for local_offset in (0..chars.len()).step_by(KNOWLEDGE_STRIDE) {
            let char_length = KNOWLEDGE_WINDOW.min(chars.len() - local_offset);
            let snippet_lower: String = chars[local_offset..local_offset + char_length]
                .iter()
                .collect::<String>()
                .to_lowercase();
            let mut search_text = String::with_capacity(prefix_lower.len() + snippet_lower.len());
            search_text.push_str(&prefix_lower);
            search_text.push_str(&snippet_lower);
            let candidate_hit = name_hit
                || query_terms
                    .iter()
                    .any(|term| search_text.contains(term) || param_hit_for(term));
            if !candidate_hit {
                continue;
            }
            let term_hits = scoring_terms
                .iter()
                .filter(|term| search_text.contains(term.as_str()) || param_hit_for(term.as_str()))
                .count() as i64;
            scored.push(ScoredWindow {
                id: row.id.clone(),
                version: version.clone(),
                kind: row.kind.clone(),
                entry_id: row.entry_id.clone(),
                path: row.path.clone(),
                statement_id: row.statement_id.clone(),
                char_offset: row.entry_offset + local_offset,
                statement_offset: local_offset,
                char_length,
                name_hit,
                name_term_hits,
                term_hits,
            });
        }
    }

    scored.sort_by(|a, b| {
        Reverse(a.name_hit)
            .cmp(&Reverse(b.name_hit))
            .then_with(|| Reverse(a.name_term_hits).cmp(&Reverse(b.name_term_hits)))
            .then_with(|| Reverse(a.term_hits).cmp(&Reverse(b.term_hits)))
            .then_with(|| a.id.to_lowercase().cmp(&b.id.to_lowercase()))
            .then_with(|| a.id.cmp(&b.id))
            .then_with(|| json_sort_key(&a.entry_id).cmp(&json_sort_key(&b.entry_id)))
            .then_with(|| json_sort_key(&a.path).cmp(&json_sort_key(&b.path)))
            .then_with(|| json_sort_key(&a.statement_id).cmp(&json_sort_key(&b.statement_id)))
            .then_with(|| a.char_offset.cmp(&b.char_offset))
    });

    scored
        .into_iter()
        .skip(consumed)
        .take(quota)
        .map(|item| {
            let entry = json!({
                "entry_id": item.entry_id,
                "path": item.path,
                "statement_id": item.statement_id,
            });
            let record = knowledge_record_id(
                space,
                &json!({"id": item.id, "version": item.version}),
                &entry,
                item.char_offset,
            );
            let score = i64::from(item.name_hit) * score_base * score_base
                + item.name_term_hits * score_base
                + item.term_hits;
            json!({
                "id": item.id,
                "version": item.version,
                "kind": item.kind,
                "record_id": record,
                "projection_version": KNOWLEDGE_PROJECTION,
                "channel": "lexical",
                "name_hit": item.name_hit,
                "name_term_hits": item.name_term_hits,
                "term_hits": item.term_hits,
                "matches": [{
                    "fragment_id": record,
                    "entry_id": entry["entry_id"],
                    "path": entry["path"],
                    "statement_id": entry["statement_id"],
                    "statement_offset": item.statement_offset as u64,
                    "offset": item.char_offset,
                    "length": item.char_length as u64,
                    "content_hash": null,
                    "score": score,
                }],
            })
        })
        .collect()
}

// 正式知识和可重建索引共用范围含义；范围不提供身份、来源或执行授权。
#[derive(Clone, Debug, Default)]
pub struct KnowledgeSearchScope {
    pub kinds: Vec<String>,
    pub anchor: Option<String>,
    pub domain: Option<String>,
}

impl KnowledgeSearchScope {
    // 工具入口已按SearchInput校验过参数（外部输入在对应边界只校验一次，内部传
    // 类型）；这里只做范围含义的换算，不重复Schema校验。
    pub fn from_validated(input: &Value) -> Result<Self> {
        let kinds = input["kinds"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|kind| {
                kind.as_str()
                    .map(str::to_owned)
                    .ok_or(Error::new("invalid_input"))
            })
            .collect::<Result<_>>()?;
        let anchor = input["related_object_id"].as_str().map(str::to_owned);
        let domain = input["business_domain"].as_str().map(str::to_owned);
        if domain
            .as_ref()
            .is_some_and(|domain| domain.trim().is_empty())
        {
            return Err(Error::new("invalid_input"));
        }
        Ok(Self {
            kinds,
            anchor,
            domain,
        })
    }

    pub fn is_unscoped(&self) -> bool {
        self.kinds.is_empty() && self.anchor.is_none() && self.domain.is_none()
    }

    pub fn matches(&self, object: &Value) -> bool {
        (self.kinds.is_empty()
            || object["kind"]
                .as_str()
                .is_some_and(|kind| self.kinds.iter().any(|wanted| wanted == kind)))
            && self
                .anchor
                .as_ref()
                .is_none_or(|anchor| matches_anchor(object, anchor))
            && self.domain.as_ref().is_none_or(|domain| {
                object["entries"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|entry| matches_domain(entry, domain))
            })
    }

    // SQL列参数只来自固定代码；范围值全部绑定并在LIMIT前过滤。
    // COUNT标量子查询避免MySQL将相关JSON_TABLE错误改排为先于外层的semijoin。
    pub fn push_constraints(
        &self,
        sql: &mut QueryBuilder<MySql>,
        id: &'static str,
        kind: &'static str,
        body: &'static str,
    ) {
        if !self.kinds.is_empty() {
            sql.push(" AND BINARY ").push(kind).push(" IN (");
            let mut kinds = sql.separated(",");
            for value in &self.kinds {
                kinds.push_bind(value.clone());
            }
            sql.push(")");
        }
        if let Some(anchor) = &self.anchor {
            sql.push(" AND (BINARY ").push(id).push("=BINARY ").push_bind(anchor.clone())
                .push(" OR JSON_CONTAINS(JSON_EXTRACT(").push(body).push(",'$.related_ids'),JSON_QUOTE(").push_bind(anchor.clone()).push(")) OR (SELECT COUNT(*) FROM JSON_TABLE(")
                .push(body).push(",'$.entries[*]' COLUMNS (entry JSON PATH '$')) AS scope_relation WHERE (JSON_UNQUOTE(JSON_EXTRACT(scope_relation.entry,'$.effective_structure.kind')) IN ('field','metric') AND JSON_CONTAINS(JSON_EXTRACT(scope_relation.entry,'$.effective_structure.table.object_id'),JSON_QUOTE(")
                .push_bind(anchor.clone()).push("))) OR (JSON_UNQUOTE(JSON_EXTRACT(scope_relation.entry,'$.effective_structure.kind'))='relationship' AND (JSON_CONTAINS(JSON_EXTRACT(scope_relation.entry,'$.effective_structure.left_table.object_id'),JSON_QUOTE(")
                .push_bind(anchor.clone()).push(")) OR JSON_CONTAINS(JSON_EXTRACT(scope_relation.entry,'$.effective_structure.right_table.object_id'),JSON_QUOTE(")
                .push_bind(anchor.clone()).push(")))) OR (JSON_UNQUOTE(JSON_EXTRACT(scope_relation.entry,'$.effective_structure.kind'))='query_example' AND (JSON_CONTAINS(JSON_EXTRACT(scope_relation.entry,'$.effective_structure.dependencies[*].object_id'),JSON_QUOTE(")
                .push_bind(anchor.clone()).push(")) OR JSON_CONTAINS(JSON_EXTRACT(scope_relation.entry,'$.effective_structure.verification.evidence_refs[*].object_id'),JSON_QUOTE(")
                .push_bind(anchor.clone()).push(")))))>0)");
        }
        if let Some(domain) = &self.domain {
            sql.push(" AND (SELECT COUNT(*) FROM JSON_TABLE(").push(body)
                .push(",'$.entries[*]' COLUMNS (entry JSON PATH '$')) AS scope_domain WHERE BINARY JSON_UNQUOTE(JSON_EXTRACT(scope_domain.entry,'$.path'))=BINARY 'business_domain' AND BINARY JSON_UNQUOTE(JSON_EXTRACT(scope_domain.entry,'$.effective_value'))=BINARY ")
                .push_bind(domain.clone()).push(" AND ((JSON_TYPE(JSON_EXTRACT(scope_domain.entry,'$.human_override'))='OBJECT' AND JSON_UNQUOTE(JSON_EXTRACT(scope_domain.entry,'$.review_state'))='confirmed' AND JSON_TYPE(JSON_EXTRACT(scope_domain.entry,'$.human_override.value'))='STRING' AND BINARY JSON_UNQUOTE(JSON_EXTRACT(scope_domain.entry,'$.human_override.value'))=BINARY ")
                .push_bind(domain.clone()).push(") OR ((JSON_TYPE(JSON_EXTRACT(scope_domain.entry,'$.human_override')) IS NULL OR JSON_TYPE(JSON_EXTRACT(scope_domain.entry,'$.human_override'))='NULL') AND COALESCE(JSON_TYPE(JSON_EXTRACT(scope_domain.entry,'$.suggestion.value'))='STRING' AND CHAR_LENGTH(JSON_UNQUOTE(JSON_EXTRACT(scope_domain.entry,'$.suggestion.value')))>0,FALSE)=FALSE AND JSON_UNQUOTE(JSON_EXTRACT(scope_domain.entry,'$.source_facts.complete'))='true' AND JSON_TYPE(JSON_EXTRACT(scope_domain.entry,'$.source_facts.source_id'))='STRING' AND CHAR_LENGTH(JSON_UNQUOTE(JSON_EXTRACT(scope_domain.entry,'$.source_facts.source_id')))>0 AND JSON_TYPE(JSON_EXTRACT(scope_domain.entry,'$.source_facts.version'))='STRING' AND JSON_UNQUOTE(JSON_EXTRACT(scope_domain.entry,'$.source_facts.version')) REGEXP '^(0|[1-9][0-9]{0,19})$' AND BINARY CAST(CAST(JSON_UNQUOTE(JSON_EXTRACT(scope_domain.entry,'$.source_facts.version')) AS UNSIGNED) AS CHAR)=BINARY JSON_UNQUOTE(JSON_EXTRACT(scope_domain.entry,'$.source_facts.version')) AND BINARY JSON_UNQUOTE(JSON_EXTRACT(scope_domain.entry,'$.source_facts.classification')) IN ('source_text','authored_definition') AND JSON_TYPE(JSON_EXTRACT(scope_domain.entry,'$.source_facts.value'))='STRING' AND BINARY JSON_UNQUOTE(JSON_EXTRACT(scope_domain.entry,'$.source_facts.value'))=BINARY ")
                .push_bind(domain.clone()).push(")))>0");
        }
    }
}

fn matches_anchor(object: &Value, anchor: &str) -> bool {
    object["id"] == anchor
        || object["related_ids"]
            .as_array()
            .is_some_and(|ids| ids.iter().any(|id| id == anchor))
        || object["entries"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|entry| {
                let structure = &entry["effective_structure"];
                match structure["kind"].as_str() {
                    Some("field" | "metric") => structure["table"]["object_id"] == anchor,
                    Some("relationship") => {
                        structure["left_table"]["object_id"] == anchor
                            || structure["right_table"]["object_id"] == anchor
                    }
                    Some("query_example") => [
                        &structure["dependencies"],
                        &structure["verification"]["evidence_refs"],
                    ]
                    .iter()
                    .any(|references| {
                        references.as_array().is_some_and(|items| {
                            items
                                .iter()
                                .any(|reference| reference["object_id"] == anchor)
                        })
                    }),
                    _ => false,
                }
            })
}

fn matches_domain(entry: &Value, domain: &str) -> bool {
    if entry["path"] != "business_domain" || entry["effective_value"] != domain {
        return false;
    }
    if entry["human_override"].is_object() {
        return entry["review_state"] == "confirmed" && entry["human_override"]["value"] == domain;
    }
    let facts = &entry["source_facts"];
    !entry["suggestion"]["value"]
        .as_str()
        .is_some_and(|value| !value.is_empty())
        && facts["value"] == domain
        && facts["complete"] == true
        && matches!(
            facts["classification"].as_str(),
            Some("source_text" | "authored_definition")
        )
        && facts["source_id"].as_str().is_some_and(|id| !id.is_empty())
        && facts["version"].as_str().is_some_and(|version| {
            version.parse::<u64>().is_ok()
                && version.bytes().all(|byte| byte.is_ascii_digit())
                && (version == "0" || !version.starts_with('0'))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn object() -> Value {
        json!({"id":"metric-sales","kind":"metric","related_ids":["table-purchases"],"entries":[{
            "path":"business_domain","effective_value":"合成零售","review_state":"unverified","human_override":null,"suggestion":{},
            "source_facts":{"value":"合成零售","classification":"authored_definition","complete":true,"source_id":"guide","version":"1"}
        }]})
    }
    #[test]
    fn default_scope_keeps_old_calls_and_scopes_are_combined() {
        let source = object();
        assert!(KnowledgeSearchScope::default().matches(&source));
        let scope=KnowledgeSearchScope::from_validated(&json!({"query":"收入","kinds":["metric"],"related_object_id":"table-purchases","business_domain":"合成零售"})).unwrap();
        assert!(scope.matches(&source));
        assert!(
            !KnowledgeSearchScope {
                kinds: vec!["document".into()],
                ..scope.clone()
            }
            .matches(&source)
        );
        assert!(
            !KnowledgeSearchScope {
                anchor: Some("other-table".into()),
                ..scope.clone()
            }
            .matches(&source)
        );
        assert!(
            !KnowledgeSearchScope {
                domain: Some("其他业务".into()),
                ..scope
            }
            .matches(&source)
        );
    }
    #[test]
    fn domain_comes_from_an_explicit_valid_layer() {
        let scope = KnowledgeSearchScope {
            domain: Some("合成零售".into()),
            ..Default::default()
        };
        let mut source = object();
        assert!(scope.matches(&source));
        source["entries"][0]["suggestion"]["value"] = json!("合成零售");
        assert!(!scope.matches(&source));
        source["entries"][0]["human_override"] = json!({"value":"合成零售"});
        source["entries"][0]["review_state"] = json!("confirmed");
        assert!(scope.matches(&source));
        source["entries"][0]["review_state"] = json!("needs_review");
        assert!(!scope.matches(&source));
    }
    #[test]
    fn domain_is_exact_and_never_guessed_from_name_or_free_text() {
        let mut source = object();
        source["entries"][0]["path"] = json!("description");
        source["name"] = json!("合成零售");
        let scope = KnowledgeSearchScope {
            domain: Some("合成零售".into()),
            ..Default::default()
        };
        assert!(!scope.matches(&source));
        source["entries"][0]["path"] = json!("business_domain");
        assert!(
            !KnowledgeSearchScope {
                domain: Some("合成零售 ".into()),
                ..Default::default()
            }
            .matches(&source)
        );
    }
    #[test]
    fn anchor_can_use_an_effective_structural_reference() {
        let mut source = object();
        source["related_ids"] = json!([]);
        source["entries"][0]["effective_structure"] =
            json!({"kind":"metric","table":{"object_id":"table-purchases","version":"1"}});
        let scope = KnowledgeSearchScope {
            anchor: Some("table-purchases".into()),
            ..Default::default()
        };
        assert!(scope.matches(&source));
        source["entries"][0]["effective_structure"] = Value::Null;
        assert!(!scope.matches(&source));
    }
    #[test]
    fn query_example_anchor_matches_complete_dependencies_and_verification() {
        let mut source = object();
        source["kind"] = json!("query_example");
        source["related_ids"] = json!([]);
        source["entries"][0]["effective_structure"] = json!({"kind":"query_example",
            "dependencies":[{"object_id":"metric-lines","version":"1","path":"body"}],
            "verification":{"note":"核对粒度","evidence_refs":[{"object_id":"guide-grain","version":"2","path":"limits"}]}});
        for anchor in ["metric-lines", "guide-grain"] {
            let scope = KnowledgeSearchScope {
                anchor: Some(anchor.into()),
                ..Default::default()
            };
            assert!(scope.matches(&source));
        }
        let scope = KnowledgeSearchScope {
            anchor: Some("absent".into()),
            ..Default::default()
        };
        assert!(!scope.matches(&source));
    }
    #[test]
    fn scope_values_are_bound_and_never_become_sql() {
        let scope = KnowledgeSearchScope {
            domain: Some("x' OR true --".into()),
            anchor: Some("table-purchases".into()),
            kinds: vec!["metric".into()],
        };
        let mut sql = QueryBuilder::<MySql>::new("SELECT id FROM knowledge_objects WHERE true");
        scope.push_constraints(&mut sql, "id", "kind", "body");
        let statement = sql.sql();
        let statement = statement.as_str();
        assert!(!statement.contains("x' OR true --"));
        assert!(!statement.contains("table-purchases"));
        assert!(statement.contains("JSON_TABLE"));
    }
    #[test]
    fn lexical_window_scoring_matches_sliding_windows_and_query_example_parameters() {
        let long_text = format!("{}语音任务达成率指标口径说明", "a".repeat(300));
        let rows = vec![
            LexicalEntryRow {
                id: "metric-rate".into(),
                version: 1,
                name: "语音任务达成率".into(),
                kind: "metric".into(),
                entry_id: Some(json!("definition")),
                path: Some(json!("definition")),
                statement_id: None,
                label: "口径定义".into(),
                is_query_example: false,
                question: String::new(),
                parameters: json!([]),
                text: long_text.clone(),
                entry_offset: 0,
            },
            LexicalEntryRow {
                id: "doc-rate".into(),
                version: 1,
                name: "座舱说明".into(),
                kind: "document".into(),
                entry_id: Some(json!("body")),
                path: Some(json!("body")),
                statement_id: None,
                label: "正文".into(),
                is_query_example: false,
                question: String::new(),
                parameters: json!([]),
                text: format!("{}语音{}语音任务达成率", "b".repeat(10), "c".repeat(360)),
                entry_offset: 0,
            },
            LexicalEntryRow {
                id: "example-voice".into(),
                version: 2,
                name: "月度拆解模板".into(),
                kind: "query_example".into(),
                entry_id: Some(json!("sql")),
                path: Some(json!("sql")),
                statement_id: None,
                label: "示例".into(),
                is_query_example: true,
                question: "按月查看统计".into(),
                parameters: json!([{"name":"build_id","type":"string","description":"语音任务达成率版本过滤"}]),
                text: "SELECT 1".into(),
                entry_offset: 0,
            },
        ];
        let terms = vec!["语音任务达成率".into(), "语音".into(), "达成".into()];
        let hits =
            score_lexical_entry_windows("demo", "语音任务达成率", &terms, &terms, rows, 10, 0);
        // metric-rate 因 name_hit 排最前，同分按 char_offset 升序（0 在 280 前）；doc-rate 窗口 280 的 term_hits=3 排在窗口 0 (term_hits=1) 前面。
        assert_eq!(hits.len(), 5);
        assert_eq!(hits[0]["id"], "metric-rate");
        assert_eq!(hits[0]["matches"][0]["offset"], 0);
        assert_eq!(hits[0]["name_hit"], true);
        assert_eq!(hits[1]["id"], "metric-rate");
        assert_eq!(hits[1]["matches"][0]["offset"], 280);
        assert_eq!(hits[2]["id"], "doc-rate");
        assert_eq!(hits[2]["matches"][0]["offset"], 280);
        assert_eq!(hits[2]["term_hits"], 3);
        assert_eq!(hits[3]["id"], "example-voice");
        assert_eq!(hits[3]["term_hits"], 3);
        assert_eq!(hits[4]["id"], "doc-rate");
        assert_eq!(hits[4]["matches"][0]["offset"], 0);
        assert_eq!(hits[4]["term_hits"], 1);
        // consumed/quota 切片按排序后的窗口位置推进。
        let paged = score_lexical_entry_windows(
            "demo",
            "语音任务达成率",
            &terms,
            &terms,
            vec![LexicalEntryRow {
                id: "metric-rate".into(),
                version: 1,
                name: "语音任务达成率".into(),
                kind: "metric".into(),
                entry_id: Some(json!("definition")),
                path: Some(json!("definition")),
                statement_id: None,
                label: "口径定义".into(),
                is_query_example: false,
                question: String::new(),
                parameters: json!([]),
                text: long_text,
                entry_offset: 0,
            }],
            1,
            1,
        );
        assert_eq!(paged.len(), 1);
        assert_eq!(paged[0]["matches"][0]["offset"], 280);
    }
}
