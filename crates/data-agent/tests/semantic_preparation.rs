use data_agent::{
    contracts::{
        self,
        generated::{
            Directory, DirectoryView, KnowledgeBatchEdit, KnowledgeDocumentEdit,
            KnowledgeDocumentEditPartClass, KnowledgeEdit, KnowledgeEditGroup, KnowledgeEntryBatch,
            KnowledgeEntryEdit, KnowledgeListQuery, MemoryState, VersionCommand,
        },
    },
    modules::{access, ingestion::preparation, knowledge},
    persistence::{self, AppTx},
    types::AccessContext,
    use_cases,
};
use serde_json::{Value, json};
use sqlx::Row;

#[tokio::test]
async fn knowledge_without_prepared_relations_remains_readable_under_its_response_contract() {
    let pool = persistence::connect(
        &std::env::var("DATA_AGENT_DATABASE_URL").expect("isolated harness database"),
    )
    .await
    .unwrap();
    let ctx = AccessContext {
        user_id: "alice".into(),
        space_id: "demo".into(),
        request_id: "synthetic-knowledge-without-preparation".into(),
        table_access: None,
    };
    let mut tx = AppTx::begin(&pool).await.unwrap();
    let object = knowledge::create_in_tx(
        &mut tx,
        &ctx,
        &json!({
            "operation_id":"create-unprepared-term", "kind":"term", "name":"合成唤醒定义",
            "body":"一次唤醒对应一个会话入口", "related_ids":[], "source_url":null,
            "structured_value":null
        }),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let mut tx = AppTx::begin(&pool).await.unwrap();
    let read = knowledge::read_in_tx(&mut tx, &ctx, object["id"].as_str().unwrap(), None, true)
        .await
        .unwrap();
    contracts::validate("KnowledgeObject", &read).unwrap();
    assert_eq!(
        read["entries"][0]["effective_value"],
        "一次唤醒对应一个会话入口"
    );
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn source_target_catalog_keeps_metadata_order_with_large_source_quotes() {
    let pool = persistence::connect(
        &std::env::var("DATA_AGENT_DATABASE_URL").expect("isolated harness database"),
    )
    .await
    .unwrap();
    let ctx = AccessContext {
        user_id: "alice".into(),
        space_id: "demo".into(),
        request_id: "synthetic-wide-source-targets".into(),
        table_access: None,
    };
    let source = "synthetic-wide-source-targets";
    let mut expected = Vec::new();
    for index in 0..2 {
        let mut tx = AppTx::begin(&pool).await.unwrap();
        let object = knowledge::create_in_tx(
            &mut tx,
            &ctx,
            &json!({"operation_id":format!("wide-target-{index}"), "kind":"term",
                "name":format!("合成整理对象{index}"), "body":"对象正文不进入整理目标目录。",
                "related_ids":[], "source_url":null, "structured_value":null}),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        // 复现真实整理后积累的大原文引用；本接口仅消费条目身份，不应排序整份正文。
        sqlx::query("UPDATE knowledge_objects SET source_id=?,body=JSON_SET(body,'$.entries[0].source_facts',JSON_OBJECT('complete',FALSE,'gap','合成宽材料','quote',REPEAT('合成引文。',30000))) WHERE id=?")
            .bind(source)
            .bind(object["id"].as_str().unwrap())
            .execute(&pool)
            .await
            .unwrap();
        expected.push(json!({"id":object["id"],"kind":"term","version":"1","name":object["name"],
            "entries":[{"entry_id":object["entries"][0]["entry_id"],"path":object["entries"][0]["path"],"label":object["entries"][0]["label"]}]}));
    }
    expected.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    let mut tx = AppTx::begin(&pool).await.unwrap();
    let targets = knowledge::source_objects_in_tx(&mut tx, &ctx, source)
        .await
        .unwrap();
    assert_eq!(
        targets, expected,
        "宽原文不改变整理目录的身份、版本、顺序和条目元数据"
    );
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn prepared_statement_keeps_support_and_host_origin_without_replacing_human_text() {
    let pool = persistence::connect(
        &std::env::var("DATA_AGENT_DATABASE_URL").expect("isolated harness database"),
    )
    .await
    .unwrap();
    let ctx = AccessContext {
        user_id: "alice".into(),
        space_id: "demo".into(),
        request_id: "synthetic-source-preparation".into(),
        table_access: None,
    };
    let mut tx = AppTx::begin(&pool).await.unwrap();
    let object = knowledge::create_in_tx(
        &mut tx,
        &ctx,
        &json!({
            "operation_id":"create-prepared-term", "kind":"term", "name":"合成识别率",
            "body":"维护者确认的识别率定义", "related_ids":[], "source_url":null,
            "structured_value":null
        }),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let citation = json!({"source":{"kind":"document","id":"synthetic-voice-guide"},
        "revision":"1","locator":{"offset":100000,"length":12}});
    let result = json!({"statements":[{
        "key":"recognition-rate", "target":{"object_id":object["id"],"version":"1","path":"body"},
        "text":"识别率分母排除取消请求。", "scope_text":"正式语音请求",
        "citations":[citation], "supports":[{"key":"cancelled-requests", "role":"exception",
            "reference":{"kind":"source","citation":citation},
            "content":"识别率分母排除取消请求。",
            "embedded_in":{"field":"text","locator":{"offset":0,"length":12}}}]
    }],"relations":[],"unresolved":[],"semantic_status":"ready"});
    let source = contracts::decode("SourceKey", citation["source"].clone()).unwrap();
    let mut tx = AppTx::begin(&pool).await.unwrap();
    let saved = knowledge::apply_preparation_in_tx(
        &mut tx,
        &ctx,
        "prepare-statement",
        &source,
        "1",
        &result,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(saved.len(), 1);
    let entry = &saved[0]["entries"][0];
    assert_eq!(entry["effective_value"], "维护者确认的识别率定义");
    assert!(entry["statements"].as_array().unwrap().is_empty());
    let suggestion = &entry["suggestion"]["statements"][0];
    assert_eq!(suggestion["origin"], "model_inference");
    assert_eq!(
        suggestion["supports"][0]["content"],
        "识别率分母排除取消请求。"
    );
    assert_eq!(suggestion["citations"][0]["locator"]["offset"], 100000);
    assert!(!suggestion["statement_id"].as_str().unwrap().is_empty());
    let mut tx = AppTx::begin(&pool).await.unwrap();
    let replay = knowledge::apply_preparation_in_tx(
        &mut tx,
        &ctx,
        "prepare-statement",
        &source,
        "1",
        &result,
    )
    .await
    .unwrap();
    assert_eq!(replay, saved, "原批次重放不生成新修订或新陈述身份");
    tx.commit().await.unwrap();
}

// 来源准备状态机：只有无在途调用才可开批，在途调用受租约保护，
// 过期转unknown终态，应用后按覆盖完成与未解释项判定ready/partial。
#[tokio::test]
async fn source_preparation_state_machine_guards_in_flight_calls_and_readiness() {
    let pool = persistence::connect(
        &std::env::var("DATA_AGENT_DATABASE_URL").expect("isolated harness database"),
    )
    .await
    .unwrap();
    let ctx = AccessContext {
        user_id: "alice".into(),
        space_id: "demo".into(),
        request_id: "synthetic-preparation-state".into(),
        table_access: None,
    };
    let source = format!(
        "catalog-{}",
        &data_agent::types::fingerprint(&json!([
            "prep-state",
            ctx.request_id,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ]))[..48]
    );
    let revision = 7u64;
    let frozen = json!({"source":{"kind":"platform","id":source},"revision":"7",
        "segments":[],"next_cursor":null,"objects":[],
        "coverage":{"batch_start":0,"batch_segments":1,"batch_chars":10,"final_batch":false}});

    let mut tx = AppTx::begin(&pool).await.unwrap();
    preparation::ensure_preparation_in_tx(
        &mut tx,
        &ctx.space_id,
        &source,
        revision,
        "input-fp",
        "dep-fp",
    )
    .await
    .unwrap();
    preparation::begin_batch_in_tx(&mut tx, &source, revision, &frozen, "dep-fp", 60)
        .await
        .unwrap();
    let opened = preparation::read_preparation_in_tx(&mut tx, &ctx.space_id, &source, revision)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(opened["call_state"], "analysis");
    assert_eq!(opened["batch_sequence"], 1);
    assert_eq!(opened["lease_valid"], true);
    assert_eq!(opened["semantic_status"], "pending");
    // 在途调用未到期前不得重复开批，也不得被过期清扫误伤。
    assert_eq!(
        preparation::begin_batch_in_tx(&mut tx, &source, revision, &frozen, "dep-fp", 60)
            .await
            .unwrap_err()
            .code,
        "version_conflict"
    );
    preparation::expire_issued_preparations_in_tx(&mut tx)
        .await
        .unwrap();
    let still_in_flight =
        preparation::read_preparation_in_tx(&mut tx, &ctx.space_id, &source, revision)
            .await
            .unwrap()
            .unwrap();
    assert_eq!(still_in_flight["call_state"], "analysis");
    // 分析成果须在租约内登记复核；复核成果应用前先落库转applying（此后应用
    // 事务回滚可从已提交输出恢复），登记后才可以应用并推进。
    preparation::stage_draft_in_tx(&mut tx, &source, revision, &json!({"statements":[]}), 60)
        .await
        .unwrap();
    assert_eq!(
        preparation::stage_draft_in_tx(&mut tx, &source, revision, &json!({"statements":[]}), 60)
            .await
            .unwrap_err()
            .code,
        "lease_lost"
    );
    preparation::stage_apply_in_tx(&mut tx, &source, revision, &json!({"statements":[]}))
        .await
        .unwrap();
    preparation::complete_batch_in_tx(
        &mut tx,
        &source,
        revision,
        Some(
            &json!({"binding":"sql","segmentation_version":"source-structure-1","next_offset":900}),
        ),
        1,
        900,
        &["税费口径未解释".to_owned()],
    )
    .await
    .unwrap();
    let partial = preparation::read_preparation_in_tx(&mut tx, &ctx.space_id, &source, revision)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(partial["semantic_status"], "partial");
    assert_eq!(partial["call_state"], serde_json::Value::Null);
    assert_eq!(partial["segments_read"], 1);
    assert_eq!(partial["covered_chars"], 900);
    assert_eq!(partial["unresolved"], json!(["税费口径未解释"]));
    // 覆盖完成且未解释项清空才允许ready；早前批次的partial不永久压制ready。
    preparation::begin_batch_in_tx(&mut tx, &source, revision, &frozen, "dep-fp", 60)
        .await
        .unwrap();
    preparation::stage_draft_in_tx(&mut tx, &source, revision, &json!({"statements":[]}), 60)
        .await
        .unwrap();
    preparation::stage_apply_in_tx(&mut tx, &source, revision, &json!({"statements":[]}))
        .await
        .unwrap();
    preparation::complete_batch_in_tx(&mut tx, &source, revision, None, 2, 100, &[])
        .await
        .unwrap();
    let ready = preparation::read_preparation_in_tx(&mut tx, &ctx.space_id, &source, revision)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ready["semantic_status"], "ready");
    assert_eq!(ready["batch_sequence"], 2);
    assert_eq!(ready["segments_read"], 3);
    tx.commit().await.unwrap();
    // 过期在途调用按unknown终态记录；已知失败清理在途状态后允许新的调用身份。
    // 人工过期SQL在池连接上执行，不与持有行锁的事务互相等待。
    let mut tx = AppTx::begin(&pool).await.unwrap();
    preparation::begin_batch_in_tx(&mut tx, &source, revision, &frozen, "dep-fp", 60)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    sqlx::query("UPDATE source_preparations SET issued_until=TIMESTAMPADD(SECOND,-1,UTC_TIMESTAMP(3)) WHERE source_id=?")
        .bind(&source)
        .execute(&pool)
        .await
        .unwrap();
    let mut tx = AppTx::begin(&pool).await.unwrap();
    preparation::expire_issued_preparations_in_tx(&mut tx)
        .await
        .unwrap();
    let unknown = preparation::read_preparation_in_tx(&mut tx, &ctx.space_id, &source, revision)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(unknown["call_state"], "unknown");
    assert_eq!(unknown["error_code"], "model_unknown");
    preparation::fail_preparation_in_tx(&mut tx, &source, revision, "model_unknown")
        .await
        .unwrap();
    let failed = preparation::read_preparation_in_tx(&mut tx, &ctx.space_id, &source, revision)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(failed["semantic_status"], "failed");
    tx.commit().await.unwrap();
}

fn unique_tag(prefix: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!(
        "{prefix}-{}",
        &data_agent::types::fingerprint(&json!([prefix, nanos]))[..16]
    )
}

fn assert_omits_semantic_relations(object: &Value, context: &str) {
    assert!(
        object.get("semantic_relations").is_none(),
        "{context} 不得返回内部字段 semantic_relations"
    );
    contracts::validate("KnowledgeObject", object).unwrap();
}

fn sample_relation(
    object_id: &str,
    version: &str,
    path: &str,
    source_id: &str,
    key: &str,
) -> Value {
    let citation = json!({
        "source": {"kind": "document", "id": source_id},
        "revision": "1",
        "locator": {"offset": 0, "length": 8}
    });
    json!({
        "relation_id": data_agent::types::fingerprint(&json!(["relation", {"kind": "document", "id": source_id}, object_id, key])),
        "subject": {"object_id": object_id, "version": version, "path": path},
        "predicate": "computes",
        "target": {"kind": "source", "citation": citation},
        "scope_text": "",
        "citations": [citation],
        "origin": "model_inference"
    })
}

async fn read_relation_rows(pool: &sqlx::MySqlPool, subject_id: &str) -> Vec<(String, u64, Value)> {
    let rows = sqlx::query(
        "SELECT relation_id, subject_version, body FROM knowledge_relations WHERE subject_id=? ORDER BY relation_id",
    )
    .bind(subject_id)
    .fetch_all(pool)
    .await
    .unwrap();
    rows.into_iter()
        .map(|row| {
            (
                row.get::<String, _>("relation_id"),
                row.get::<u64, _>("subject_version"),
                row.get::<sqlx::types::Json<Value>, _>("body").0,
            )
        })
        .collect()
}

#[tokio::test]
async fn prepared_relations_preserve_subject_version_across_edits_state_changes_and_second_source()
{
    let pool = persistence::connect(
        &std::env::var("DATA_AGENT_DATABASE_URL").expect("isolated harness database"),
    )
    .await
    .unwrap();
    let tag = unique_tag("rel-ver");
    let ctx = AccessContext {
        user_id: "alice".into(),
        space_id: "demo".into(),
        request_id: format!("req-{tag}"),
        table_access: None,
    };
    let mut tx = AppTx::begin(&pool).await.unwrap();
    let created = knowledge::create_in_tx(
        &mut tx,
        &ctx,
        &json!({
            "operation_id": format!("create-{tag}"),
            "kind": "term",
            "name": format!("合成关系版本保护-{tag}"),
            "body": "初始术语正文",
            "related_ids": [],
            "source_url": null,
            "structured_value": null
        }),
    )
    .await
    .unwrap();
    let object_id = created["id"].as_str().unwrap().to_owned();
    access::register_creator_in_tx(&mut tx, &ctx, &object_id)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(created["version"], "1");

    // 首次来源整理：读取对象冻结版本 "1"，整理后对象头推进至 "2"，关系须保持取证版本 "1"。
    let source_a_id = format!("src-a-{tag}");
    let citation_a = json!({
        "source": {"kind": "document", "id": source_a_id},
        "revision": "1",
        "locator": {"offset": 0, "length": 10}
    });
    let source_a = contracts::decode("SourceKey", citation_a["source"].clone()).unwrap();
    let prep_a = json!({
        "statements": [],
        "relations": [{
            "key": "rel-from-a",
            "subject": {"object_id": object_id, "version": "1", "path": "body"},
            "predicate": "computes",
            "target": {"kind": "source", "citation": citation_a},
            "scope_text": "",
            "citations": [citation_a]
        }],
        "unresolved": [],
        "semantic_status": "ready"
    });
    let mut tx = AppTx::begin(&pool).await.unwrap();
    let saved_a = knowledge::apply_preparation_in_tx(
        &mut tx,
        &ctx,
        &format!("prep-a-{tag}"),
        &source_a,
        "1",
        &prep_a,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(saved_a[0]["version"], "2");
    assert_eq!(
        saved_a[0]["semantic_relations"][0]["subject"]["version"],
        "1"
    );
    let rel_a_id = saved_a[0]["semantic_relations"][0]["relation_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let rows = read_relation_rows(&pool, &object_id).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, rel_a_id);
    assert_eq!(
        rows[0].1, 1,
        "SQL subject_version 必须与关系 JSON subject.version 同源"
    );
    assert_eq!(rows[0].2["subject"]["version"], "1");

    // 普通人工编辑（v2 -> v3）不改写既有关系取证版本。
    let edit_raw = json!({
        "operation_id": format!("edit-{tag}"),
        "expected_version": "2",
        "entry_id": "body",
        "value": "人工编辑后的正文"
    });
    let edited = use_cases::knowledge::write(
        &pool,
        &ctx,
        use_cases::knowledge::KnowledgeChange::Edit {
            object: &object_id,
            request: contracts::decode_ref::<KnowledgeEdit>("KnowledgeEdit", &edit_raw).unwrap(),
            raw: edit_raw,
        },
    )
    .await
    .unwrap();
    assert_eq!(edited["version"], "3");
    assert_omits_semantic_relations(&edited, "普通编辑返回");

    // 停用（v3 -> v4）与启用（v4 -> v5）同样不改写既有关系取证版本。
    let disabled = use_cases::knowledge::write(
        &pool,
        &ctx,
        use_cases::knowledge::KnowledgeChange::Version {
            object: &object_id,
            action: use_cases::knowledge::KnowledgeVersionAction::SetState(MemoryState::Disabled),
            request: VersionCommand {
                operation_id: format!("disable-{tag}"),
                expected_version: "3".into(),
            },
        },
    )
    .await
    .unwrap();
    assert_eq!(disabled["version"], "4");
    assert_omits_semantic_relations(&disabled, "停用返回");

    let enabled = use_cases::knowledge::write(
        &pool,
        &ctx,
        use_cases::knowledge::KnowledgeChange::Version {
            object: &object_id,
            action: use_cases::knowledge::KnowledgeVersionAction::SetState(MemoryState::Enabled),
            request: VersionCommand {
                operation_id: format!("enable-{tag}"),
                expected_version: "4".into(),
            },
        },
    )
    .await
    .unwrap();
    assert_eq!(enabled["version"], "5");
    assert_omits_semantic_relations(&enabled, "启用返回");

    let rows_after_lifecycle = read_relation_rows(&pool, &object_id).await;
    assert_eq!(rows_after_lifecycle.len(), 1);
    assert_eq!(rows_after_lifecycle[0].1, 1);
    assert_eq!(rows_after_lifecycle[0].2["subject"]["version"], "1");

    // 另一来源二次整理（读取冻结版本 "5"，推进对象至 "6"）：旧关系保留 "1"，新关系记录 "5"。
    let source_b_id = format!("src-b-{tag}");
    let citation_b = json!({
        "source": {"kind": "document", "id": source_b_id},
        "revision": "1",
        "locator": {"offset": 0, "length": 10}
    });
    let source_b = contracts::decode("SourceKey", citation_b["source"].clone()).unwrap();
    let prep_b = json!({
        "statements": [],
        "relations": [{
            "key": "rel-from-b",
            "subject": {"object_id": object_id, "version": "5", "path": "body"},
            "predicate": "explains",
            "target": {"kind": "source", "citation": citation_b},
            "scope_text": "",
            "citations": [citation_b]
        }],
        "unresolved": [],
        "semantic_status": "ready"
    });
    let mut tx = AppTx::begin(&pool).await.unwrap();
    let saved_b = knowledge::apply_preparation_in_tx(
        &mut tx,
        &ctx,
        &format!("prep-b-{tag}"),
        &source_b,
        "1",
        &prep_b,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(saved_b[0]["version"], "6");
    let rel_b_id = saved_b[0]["semantic_relations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["predicate"] == "explains")
        .unwrap()["relation_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let rows_final = read_relation_rows(&pool, &object_id).await;
    assert_eq!(rows_final.len(), 2);
    let row_a = rows_final.iter().find(|r| r.0 == rel_a_id).unwrap();
    let row_b = rows_final.iter().find(|r| r.0 == rel_b_id).unwrap();
    assert_eq!(row_a.1, 1, "二次整理不得改写既有关系的 SQL subject_version");
    assert_eq!(
        row_a.2["subject"]["version"], "1",
        "二次整理不得改写既有关系的 JSON subject.version"
    );
    assert_eq!(
        row_b.1, 5,
        "新关系 SQL subject_version 须记录其冻结取证版本"
    );
    assert_eq!(
        row_b.2["subject"]["version"], "5",
        "新关系 JSON subject.version 须记录其冻结取证版本"
    );

    // 内部读取也不得覆写关系的 subject.version。
    let mut tx = AppTx::begin(&pool).await.unwrap();
    let internal = knowledge::read_in_tx(&mut tx, &ctx, &object_id, None, true)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let internal_relations = internal["semantic_relations"].as_array().unwrap();
    assert_eq!(
        internal_relations
            .iter()
            .find(|r| r["relation_id"] == rel_a_id)
            .unwrap()["subject"]["version"],
        "1"
    );
    assert_eq!(
        internal_relations
            .iter()
            .find(|r| r["relation_id"] == rel_b_id)
            .unwrap()["subject"]["version"],
        "5"
    );
}

#[tokio::test]
async fn maintenance_use_cases_and_legacy_replays_omit_semantic_relations() {
    let pool = persistence::connect(
        &std::env::var("DATA_AGENT_DATABASE_URL").expect("isolated harness database"),
    )
    .await
    .unwrap();
    let tag = unique_tag("omit-rel");
    let ctx = AccessContext {
        user_id: "alice".into(),
        space_id: "demo".into(),
        request_id: format!("req-{tag}"),
        table_access: None,
    };
    let mut tx = AppTx::begin(&pool).await.unwrap();
    let seeded_demo = knowledge::read_in_tx(&mut tx, &ctx, "table-demo_order_detail", None, true)
        .await
        .is_ok();
    tx.commit().await.unwrap();
    if !seeded_demo {
        use_cases::knowledge::initialize(&pool, "demo")
            .await
            .unwrap();
    }

    // 构造带 semantic_relations 的独立术语对象与独立文档对象。
    let mut tx = AppTx::begin(&pool).await.unwrap();
    let term = knowledge::create_in_tx(
        &mut tx,
        &ctx,
        &json!({
            "operation_id": format!("create-term-{tag}"),
            "kind": "term",
            "name": format!("合成省略术语-{tag}"),
            "body": "原始术语定义",
            "related_ids": ["table-demo_order_detail"],
            "source_url": null,
            "structured_value": null
        }),
    )
    .await
    .unwrap();
    let term_id = term["id"].as_str().unwrap().to_owned();
    access::register_creator_in_tx(&mut tx, &ctx, &term_id)
        .await
        .unwrap();
    let doc = knowledge::create_in_tx(
        &mut tx,
        &ctx,
        &json!({
            "operation_id": format!("create-doc-{tag}"),
            "kind": "document",
            "name": format!("合成省略文档-{tag}"),
            "body": "# 合成文档\n\n初始文档正文。",
            "related_ids": [],
            "source_url": null,
            "structured_value": null
        }),
    )
    .await
    .unwrap();
    let doc_id = doc["id"].as_str().unwrap().to_owned();
    access::register_creator_in_tx(&mut tx, &ctx, &doc_id)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let source_id = format!("src-omit-{tag}");
    let citation = json!({
        "source": {"kind": "document", "id": source_id},
        "revision": "1",
        "locator": {"offset": 0, "length": 8}
    });
    let source = contracts::decode("SourceKey", citation["source"].clone()).unwrap();
    let mut tx = AppTx::begin(&pool).await.unwrap();
    knowledge::apply_preparation_in_tx(
        &mut tx,
        &ctx,
        &format!("prep-term-{tag}"),
        &source,
        "1",
        &json!({
            "statements": [],
            "relations": [{
                "key": "term-rel",
                "subject": {"object_id": term_id, "version": "1", "path": "body"},
                "predicate": "computes",
                "target": {"kind": "source", "citation": citation},
                "scope_text": "",
                "citations": [citation]
            }],
            "unresolved": [],
            "semantic_status": "ready"
        }),
    )
    .await
    .unwrap();
    knowledge::apply_preparation_in_tx(
        &mut tx,
        &ctx,
        &format!("prep-doc-{tag}"),
        &source,
        "1",
        &json!({
            "statements": [],
            "relations": [{
                "key": "doc-rel",
                "subject": {"object_id": doc_id, "version": "1", "path": "body"},
                "predicate": "explains",
                "target": {"kind": "source", "citation": citation},
                "scope_text": "",
                "citations": [citation]
            }],
            "unresolved": [],
            "semantic_status": "ready"
        }),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    // 1. list（目录、分组、related_id；以及独占空间内的默认无过滤分页）与 read（当前头与 ?version= 历史详情）。
    for query in [
        KnowledgeListQuery {
            after_id: None,
            directory: Some(Directory::All),
            directory_view: None,
            q: Some(tag.clone()),
            related_id: None,
            state: None,
        },
        KnowledgeListQuery {
            after_id: None,
            directory: Some(Directory::All),
            directory_view: Some(DirectoryView::Grouped),
            q: Some(tag.clone()),
            related_id: None,
            state: None,
        },
        KnowledgeListQuery {
            after_id: None,
            directory: None,
            directory_view: None,
            q: None,
            related_id: Some("table-demo_order_detail".into()),
            state: None,
        },
    ] {
        let listed = use_cases::knowledge::list(&pool, &ctx, query)
            .await
            .unwrap();
        let objects = listed["objects"].as_array().unwrap();
        assert!(!objects.is_empty());
        for object in objects {
            assert_omits_semantic_relations(object, "knowledge::list");
        }
    }
    // 独占空间内验证无过滤默认分页，避免同库底层模块测试未登记 semantic_ownership 的数据干扰。
    let isolated_ctx = AccessContext {
        user_id: "alice".into(),
        space_id: format!("space-{tag}"),
        request_id: format!("req-iso-{tag}"),
        table_access: None,
    };
    let mut tx = AppTx::begin(&pool).await.unwrap();
    let iso_term = knowledge::create_in_tx(
        &mut tx,
        &isolated_ctx,
        &json!({
            "operation_id": format!("create-iso-{tag}"),
            "kind": "term",
            "name": format!("合成独占分页术语-{tag}"),
            "body": "独占空间术语正文",
            "related_ids": [],
            "source_url": null,
            "structured_value": null
        }),
    )
    .await
    .unwrap();
    let iso_id = iso_term["id"].as_str().unwrap().to_owned();
    access::register_creator_in_tx(&mut tx, &isolated_ctx, &iso_id)
        .await
        .unwrap();
    knowledge::apply_preparation_in_tx(
        &mut tx,
        &isolated_ctx,
        &format!("prep-iso-{tag}"),
        &source,
        "1",
        &json!({
            "statements": [],
            "relations": [{
                "key": "iso-rel",
                "subject": {"object_id": iso_id, "version": "1", "path": "body"},
                "predicate": "computes",
                "target": {"kind": "source", "citation": citation},
                "scope_text": "",
                "citations": [citation]
            }],
            "unresolved": [],
            "semantic_status": "ready"
        }),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let default_listed = use_cases::knowledge::list(
        &pool,
        &isolated_ctx,
        KnowledgeListQuery {
            after_id: None,
            directory: None,
            directory_view: None,
            q: None,
            related_id: None,
            state: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(default_listed["objects"].as_array().unwrap().len(), 1);
    assert_omits_semantic_relations(&default_listed["objects"][0], "knowledge::list 默认分页");
    let head = use_cases::knowledge::read(&pool, &ctx, &term_id, None)
        .await
        .unwrap();
    assert_eq!(head["version"], "2");
    assert_omits_semantic_relations(&head, "knowledge::read 当前头");
    let historical = use_cases::knowledge::read(&pool, &ctx, &term_id, Some(2))
        .await
        .unwrap();
    assert_omits_semantic_relations(&historical, "knowledge::read 历史版本");

    // 2. write(Edit) 及库内预置带 semantic_relations 的旧回执重放。
    let edit_op = format!("write-edit-{tag}");
    let edit_raw = json!({
        "operation_id": edit_op,
        "expected_version": "2",
        "entry_id": "body",
        "value": "编辑后术语定义"
    });
    let edited = use_cases::knowledge::write(
        &pool,
        &ctx,
        use_cases::knowledge::KnowledgeChange::Edit {
            object: &term_id,
            request: contracts::decode_ref::<KnowledgeEdit>("KnowledgeEdit", &edit_raw).unwrap(),
            raw: edit_raw.clone(),
        },
    )
    .await
    .unwrap();
    assert_omits_semantic_relations(&edited, "knowledge::write Edit");
    let legacy_rel = sample_relation(&term_id, "1", "body", &source_id, "legacy-edit");
    let inject_legacy_relations = |op: String, path: &'static str, rel: Value| {
        let pool = pool.clone();
        let space = ctx.space_id.clone();
        let actor = ctx.user_id.clone();
        async move {
            let result = sqlx::query(
                "UPDATE idempotency_receipts SET response_json=JSON_SET(response_json, ?, CAST(? AS JSON)) WHERE space_id=? AND actor_id=? AND domain='knowledge' AND operation_id=?",
            )
            .bind(path)
            .bind(json!([rel]).to_string())
            .bind(space)
            .bind(actor)
            .bind(&op)
            .execute(&pool)
            .await
            .unwrap();
            assert_eq!(result.rows_affected(), 1, "应命中已落库的幂等回执行: {op}");
        }
    };
    inject_legacy_relations(edit_op.clone(), "$.semantic_relations", legacy_rel.clone()).await;
    let edited_replay = use_cases::knowledge::write(
        &pool,
        &ctx,
        use_cases::knowledge::KnowledgeChange::Edit {
            object: &term_id,
            request: contracts::decode_ref::<KnowledgeEdit>("KnowledgeEdit", &edit_raw).unwrap(),
            raw: edit_raw,
        },
    )
    .await
    .unwrap();
    assert_omits_semantic_relations(&edited_replay, "knowledge::write Edit 旧回执重放");

    // 3. write(Reanalyze) 正常执行与带 semantic_relations 的旧回执重放（覆盖早返回分支）。
    let table_head = use_cases::knowledge::read(&pool, &ctx, "table-demo_order_detail", None)
        .await
        .unwrap();
    let reanalyze_op = format!("write-reanalyze-{tag}");
    let reanalyze_cmd = VersionCommand {
        operation_id: reanalyze_op.clone(),
        expected_version: table_head["version"].as_str().unwrap().to_owned(),
    };
    let reanalyzed = use_cases::knowledge::write(
        &pool,
        &ctx,
        use_cases::knowledge::KnowledgeChange::Version {
            object: "table-demo_order_detail",
            action: use_cases::knowledge::KnowledgeVersionAction::Reanalyze,
            request: reanalyze_cmd.clone(),
        },
    )
    .await
    .unwrap();
    assert_omits_semantic_relations(&reanalyzed, "knowledge::write Reanalyze");
    let legacy_table_rel = sample_relation(
        "table-demo_order_detail",
        "1",
        "description",
        &source_id,
        "legacy-reanalyze",
    );
    inject_legacy_relations(
        reanalyze_op.clone(),
        "$.semantic_relations",
        legacy_table_rel,
    )
    .await;
    let reanalyzed_replay = use_cases::knowledge::write(
        &pool,
        &ctx,
        use_cases::knowledge::KnowledgeChange::Version {
            object: "table-demo_order_detail",
            action: use_cases::knowledge::KnowledgeVersionAction::Reanalyze,
            request: reanalyze_cmd,
        },
    )
    .await
    .unwrap();
    assert_omits_semantic_relations(&reanalyzed_replay, "knowledge::write Reanalyze 旧回执重放");

    // 4. edit_entries 正常与旧回执重放。
    let entries_op = format!("edit-entries-{tag}");
    let entries_raw = json!({
        "operation_id": entries_op,
        "expected_version": "3",
        "edits": [{"entry_id": "body", "value": "批量条目编辑后的定义"}]
    });
    let entries_req =
        contracts::decode_ref::<KnowledgeEntryBatch>("KnowledgeEntryBatch", &entries_raw).unwrap();
    let entries_saved = use_cases::knowledge::edit_entries(
        &pool,
        &ctx,
        &term_id,
        entries_req.clone(),
        entries_raw.clone(),
    )
    .await
    .unwrap();
    assert_omits_semantic_relations(&entries_saved, "knowledge::edit_entries");
    inject_legacy_relations(
        format!("{entries_op}-0"),
        "$.semantic_relations",
        legacy_rel.clone(),
    )
    .await;
    let entries_replay =
        use_cases::knowledge::edit_entries(&pool, &ctx, &term_id, entries_req, entries_raw)
            .await
            .unwrap();
    assert_omits_semantic_relations(&entries_replay, "knowledge::edit_entries 旧回执重放");

    // 5. edit_batch 正常与库内预置带 semantic_relations 的旧批量回执重放。
    let batch_op = format!("edit-batch-{tag}");
    let batch_input = KnowledgeBatchEdit {
        operation_id: batch_op.clone(),
        objects: vec![KnowledgeEditGroup {
            object_id: term_id.clone(),
            expected_version: "4".into(),
            edits: vec![KnowledgeEntryEdit {
                clear_override: None,
                entry_id: "body".into(),
                related_ids: None,
                source_url: None,
                statements: None,
                structured_value: None,
                value: "跨对象批量编辑后的定义".into(),
            }],
        }],
    };
    let batch_saved = use_cases::knowledge::edit_batch(&pool, &ctx, batch_input.clone())
        .await
        .unwrap();
    for object in batch_saved["objects"].as_array().unwrap() {
        assert_omits_semantic_relations(object, "knowledge::edit_batch");
    }
    inject_legacy_relations(
        batch_op.clone(),
        "$.objects[0].semantic_relations",
        legacy_rel.clone(),
    )
    .await;
    let batch_replay = use_cases::knowledge::edit_batch(&pool, &ctx, batch_input)
        .await
        .unwrap();
    for object in batch_replay["objects"].as_array().unwrap() {
        assert_omits_semantic_relations(object, "knowledge::edit_batch 旧回执重放");
    }

    // 5b. write(ApplyProposal) 正常与库内预置带 semantic_relations 的旧回执重放。
    let proposal_id = format!("prop-{tag}");
    let mut tx = AppTx::begin(&pool).await.unwrap();
    knowledge::propose_in_tx(
        &mut tx,
        &ctx,
        &proposal_id,
        &json!({
            "object_id": term_id,
            "base_version": "5",
            "entry_id": "body",
            "value": "提案应用后的定义",
            "reason": "验证提案应用回执省略内部字段",
            "evidence": [{"object_id": term_id, "version": "5", "path": "body"}]
        }),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let apply_op = format!("apply-prop-{tag}");
    let apply_cmd = VersionCommand {
        operation_id: apply_op.clone(),
        expected_version: "5".into(),
    };
    let applied = use_cases::knowledge::write(
        &pool,
        &ctx,
        use_cases::knowledge::KnowledgeChange::Version {
            object: &proposal_id,
            action: use_cases::knowledge::KnowledgeVersionAction::ApplyProposal,
            request: apply_cmd.clone(),
        },
    )
    .await
    .unwrap();
    assert_omits_semantic_relations(&applied, "knowledge::write ApplyProposal");
    inject_legacy_relations(apply_op.clone(), "$.semantic_relations", legacy_rel).await;
    let applied_replay = use_cases::knowledge::write(
        &pool,
        &ctx,
        use_cases::knowledge::KnowledgeChange::Version {
            object: &proposal_id,
            action: use_cases::knowledge::KnowledgeVersionAction::ApplyProposal,
            request: apply_cmd,
        },
    )
    .await
    .unwrap();
    assert_omits_semantic_relations(&applied_replay, "knowledge::write ApplyProposal 旧回执重放");

    // 6. knowledge_documents::{read, edit} 正常与旧回执重放。
    let doc_read = use_cases::knowledge_documents::read(&pool, &ctx, &doc_id)
        .await
        .unwrap();
    for part in doc_read["parts"].as_array().unwrap() {
        assert_omits_semantic_relations(part, "knowledge_documents::read");
    }
    let doc_edit_op = format!("doc-edit-{tag}");
    let doc_edit_raw = json!({
        "operation_id": doc_edit_op,
        "body": "# 合成文档\n\n人工修订后的文档正文。",
        "parts": [{"id": doc_id, "expected_version": "1"}]
    });
    let doc_edit_req = KnowledgeDocumentEdit {
        operation_id: doc_edit_op.clone(),
        body: "# 合成文档\n\n人工修订后的文档正文。".into(),
        parts: vec![KnowledgeDocumentEditPartClass {
            id: doc_id.clone(),
            expected_version: "1".into(),
        }],
        related_ids: None,
        source_url: None,
    };
    let doc_saved = use_cases::knowledge_documents::edit(
        &pool,
        &ctx,
        &doc_id,
        doc_edit_req.clone(),
        doc_edit_raw.clone(),
    )
    .await
    .unwrap();
    for part in doc_saved["parts"].as_array().unwrap() {
        assert_omits_semantic_relations(part, "knowledge_documents::edit");
    }
    let legacy_doc_rel = sample_relation(&doc_id, "1", "body", &source_id, "legacy-doc-edit");
    inject_legacy_relations(
        doc_edit_op.clone(),
        "$[0].semantic_relations",
        legacy_doc_rel,
    )
    .await;
    let doc_replay =
        use_cases::knowledge_documents::edit(&pool, &ctx, &doc_id, doc_edit_req, doc_edit_raw)
            .await
            .unwrap();
    for part in doc_replay["parts"].as_array().unwrap() {
        assert_omits_semantic_relations(part, "knowledge_documents::edit 旧回执重放");
    }
}
