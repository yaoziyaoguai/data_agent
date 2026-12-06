use super::*;
use crate::contracts;
use std::collections::{HashMap, HashSet};

struct SeedStatement {
    object_id: String,
    version: u64,
    statement_id: Option<String>,
    entry_path: Option<String>,
    layer: &'static str,
    body: Value,
}

struct SeedRelation {
    relation_id: Option<String>,
    subject_id: String,
    subject_version: u64,
    predicate: Option<String>,
    target_kind: Option<String>,
    target_id: Option<String>,
    body: Value,
}

struct PreparedSeed {
    id: String,
    kind: Option<String>,
    name: Option<String>,
    version: u64,
    state: Option<String>,
    persisted: Value,
    source_id: Option<String>,
    source_version: u64,
    fingerprint: String,
    dependencies: crate::modules::knowledge::dependency_index::ObjectDependencies,
    returned: Value,
}

// 批量首次导入新建对象：与单对象 seed_in_tx/persist_object 保持 100% 相同的投影、校验、
// 依赖索引、陈述/关系、修订归档和索引待办语义，同时将 ~7000 次逐对象往返压至数十次批处理。
pub async fn seed_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    catalog: &Value,
) -> Result<Vec<Value>> {
    let (saved, _) = seed_impl_in_tx(tx, ctx, catalog, None).await?;
    Ok(saved)
}

// 导入目录同时已知平台来源正文时，直接在内存中预填全部 target_fingerprint 后一次性落库，
// 省去写入后再回读对象与 40 次批量 UPDATE JOIN；返回未能内存补全的依赖行供调用方兜底。
pub async fn seed_with_platform_bodies_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    catalog: &Value,
    platform_bodies: &HashMap<(String, u64), String>,
) -> Result<(
    Vec<Value>,
    Vec<crate::modules::knowledge::dependency_index::DependencyRow>,
)> {
    seed_impl_in_tx(tx, ctx, catalog, Some(platform_bodies)).await
}

async fn seed_impl_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    catalog: &Value,
    platform_bodies: Option<&HashMap<(String, u64), String>>,
) -> Result<(
    Vec<Value>,
    Vec<crate::modules::knowledge::dependency_index::DependencyRow>,
)> {
    let objects = catalog["objects"]
        .as_array()
        .ok_or(Error::new("invalid_input"))?;
    if objects.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let candidate_ids: Vec<&str> = objects.iter().filter_map(|v| v["id"].as_str()).collect();
    let mut existing = HashSet::new();
    for chunk in candidate_ids.chunks(500) {
        let mut query = sqlx::QueryBuilder::<sqlx::MySql>::new(
            "SELECT id FROM knowledge_objects WHERE id IN (",
        );
        let mut keys = query.separated(",");
        for id in chunk {
            keys.push_bind(*id);
        }
        query.push(")");
        for row in query.build().fetch_all(tx.connection()).await? {
            existing.insert(row.get::<String, _>("id"));
        }
    }

    let retain_archive = crate::types::retain_public_content_archives()?;
    let mut seen = HashSet::new();
    let mut prepared = Vec::new();
    let mut statements = Vec::new();
    let mut relations = Vec::new();

    for v in objects {
        let id = v["id"].as_str().ok_or(Error::new("invalid_input"))?;
        if existing.contains(id) || !seen.insert(id.to_owned()) {
            continue;
        }
        let mut returned = v.clone();
        crate::modules::knowledge::structure::project_object(&mut returned);
        crate::modules::knowledge::preparation::project_object(&mut returned);

        let mut persisted = returned.clone();
        crate::modules::knowledge::structure::validate_single_structure(&persisted)?;
        for entry in persisted["entries"].as_array().into_iter().flatten() {
            crate::modules::knowledge::structure::validate_shape(
                &persisted,
                entry,
                &entry["effective_structure"],
            )?;
        }
        if persisted.get("created_by").is_none() {
            persisted["created_by"] = persisted["updated_by"].clone();
        }
        let version = epoch(
            persisted["version"]
                .as_str()
                .ok_or(Error::new("invalid_input"))?,
        )?;
        let source_version = epoch(persisted["source_version"].as_str().unwrap_or("0"))?;
        let value_fingerprint = fingerprint(&persisted);

        for entry in persisted["entries"].as_array().into_iter().flatten() {
            let entry_path = entry["path"].as_str().map(str::to_owned);
            for (layer, field) in [
                ("source_fact", "source_facts"),
                ("model_suggestion", "suggestion"),
                ("human_override", "human_override"),
            ] {
                for statement in entry[field]["statements"].as_array().into_iter().flatten() {
                    contracts::validate("SemanticStatement", statement)?;
                    statements.push(SeedStatement {
                        object_id: id.to_owned(),
                        version,
                        statement_id: statement["statement_id"].as_str().map(str::to_owned),
                        entry_path: entry_path.clone(),
                        layer,
                        body: statement.clone(),
                    });
                }
            }
        }
        for relation in persisted["semantic_relations"]
            .as_array()
            .into_iter()
            .flatten()
        {
            contracts::validate("SemanticRelation", relation)?;
            let subject_version = epoch(
                relation["subject"]["version"]
                    .as_str()
                    .ok_or(Error::new("invalid_input"))?,
            )?;
            let reference = &relation["target"];
            let (target_kind, target_id) = if reference["kind"] == "source" {
                (
                    reference["citation"]["source"]["kind"]
                        .as_str()
                        .map(str::to_owned),
                    reference["citation"]["source"]["id"]
                        .as_str()
                        .map(str::to_owned),
                )
            } else {
                (
                    Some("knowledge".to_owned()),
                    reference["ref"]["object_id"].as_str().map(str::to_owned),
                )
            };
            relations.push(SeedRelation {
                relation_id: relation["relation_id"].as_str().map(str::to_owned),
                subject_id: id.to_owned(),
                subject_version,
                predicate: relation["predicate"].as_str().map(str::to_owned),
                target_kind,
                target_id,
                body: relation.clone(),
            });
        }
        let dependencies =
            crate::modules::knowledge::dependency_index::rows_for_object(&persisted)?;

        prepared.push(PreparedSeed {
            id: id.to_owned(),
            kind: persisted["kind"].as_str().map(str::to_owned),
            name: persisted["name"].as_str().map(str::to_owned),
            version,
            state: persisted["state"].as_str().map(str::to_owned),
            source_id: persisted["source_id"].as_str().map(str::to_owned),
            source_version,
            fingerprint: value_fingerprint,
            persisted,
            dependencies,
            returned,
        });
    }

    if prepared.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }

    let mut missing_fp_rows = Vec::new();
    if let Some(platform_bodies) = platform_bodies {
        // 复用刚构造的 persisted 对象和已加载平台正文直接计算目标指纹，避免落库后二次回查与 UPDATE。
        let in_memory_objects: HashMap<(String, u64), usize> = prepared
            .iter()
            .enumerate()
            .map(|(index, item)| ((item.id.clone(), item.version), index))
            .collect();
        let mut external_seen = HashSet::new();
        let mut external_pairs: Vec<(String, u64)> = Vec::new();
        for item in &prepared {
            for row in &item.dependencies.rows {
                if row.target_kind != "platform"
                    && !in_memory_objects
                        .contains_key(&(row.target_id.clone(), row.target_revision))
                    && external_seen.insert((row.target_id.clone(), row.target_revision))
                {
                    external_pairs.push((row.target_id.clone(), row.target_revision));
                }
            }
        }
        let mut external_bodies: HashMap<(String, u64), Value> = HashMap::new();
        for chunk in external_pairs.chunks(200) {
            let placeholders = std::iter::repeat_n("(?,?)", chunk.len())
                .collect::<Vec<_>>()
                .join(",");
            let mut query = sqlx::query(sqlx::AssertSqlSafe(format!(
                "SELECT id AS object_id,version,body FROM knowledge_objects WHERE (id,version) IN ({placeholders}) \
                 UNION ALL SELECT v.object_id,v.version,v.archived_body FROM knowledge_revisions v \
                 WHERE (v.object_id,v.version) IN ({placeholders}) AND v.archived_body IS NOT NULL AND NOT EXISTS \
                 (SELECT 1 FROM knowledge_objects k WHERE k.id=v.object_id AND k.version=v.version)"
            )));
            for _ in 0..2 {
                for (id, revision) in chunk {
                    query = query.bind(id).bind(*revision);
                }
            }
            for record in query.fetch_all(tx.connection()).await? {
                external_bodies.insert(
                    (
                        record.get::<String, _>("object_id"),
                        record.get::<u64, _>("version"),
                    ),
                    record.get::<sqlx::types::Json<Value>, _>("body").0,
                );
            }
        }
        let mut platform_fps: HashMap<(String, u64), String> = HashMap::new();
        let mut object_fps: HashMap<(String, String, u64, String), String> = HashMap::new();
        // 先只读计算各依赖行目标指纹，再写回对应 row，避免借用冲突。
        let mut computed: Vec<Vec<Option<String>>> = Vec::with_capacity(prepared.len());
        for item in &prepared {
            let mut item_fps = Vec::with_capacity(item.dependencies.rows.len());
            for row in &item.dependencies.rows {
                let fp = if row.target_kind == "platform" {
                    let key = (row.target_id.clone(), row.target_revision);
                    if let Some(cached) = platform_fps.get(&key) {
                        Some(cached.clone())
                    } else {
                        platform_bodies.get(&key).map(|body| {
                            let value =
                                crate::modules::knowledge::dependency_index::platform_content_fingerprint(
                                    body,
                                );
                            platform_fps.insert(key, value.clone());
                            value
                        })
                    }
                } else {
                    let key = (
                        row.target_kind.clone(),
                        row.target_id.clone(),
                        row.target_revision,
                        row.target_path.clone(),
                    );
                    if let Some(cached) = object_fps.get(&key) {
                        Some(cached.clone())
                    } else {
                        let target_key = (row.target_id.clone(), row.target_revision);
                        let body = in_memory_objects
                            .get(&target_key)
                            .map(|&idx| &prepared[idx].persisted)
                            .or_else(|| external_bodies.get(&target_key));
                        body.map(|body| {
                            let value =
                                crate::modules::knowledge::dependency_index::content_fingerprint(
                                    &row.target_kind,
                                    body,
                                    &row.target_path,
                                );
                            object_fps.insert(key, value.clone());
                            value
                        })
                    }
                };
                item_fps.push(fp);
            }
            computed.push(item_fps);
        }
        for (item, item_fps) in prepared.iter_mut().zip(computed) {
            for (row, fp) in item.dependencies.rows.iter_mut().zip(item_fps) {
                if let Some(fp) = fp {
                    row.target_fingerprint = fp;
                } else if row.target_kind == "platform" {
                    missing_fp_rows.push(row.clone());
                }
            }
        }
    }

    for chunk in prepared.chunks(50) {
        let mut insert = sqlx::QueryBuilder::<sqlx::MySql>::new(
            "INSERT INTO knowledge_objects(id,space_id,kind,name,version,state,body,source_id,source_version,updated_by) ",
        );
        insert.push_values(chunk, |mut b, item| {
            b.push_bind(&item.id)
                .push_bind(&ctx.space_id)
                .push_bind(item.kind.as_deref())
                .push_bind(item.name.as_deref())
                .push_bind(item.version)
                .push_bind(item.state.as_deref())
                .push_bind(sqlx::types::Json(&item.persisted))
                .push_bind(item.source_id.as_deref())
                .push_bind(item.source_version)
                .push_bind(&ctx.user_id);
        });
        insert.push(
            " ON DUPLICATE KEY UPDATE name=VALUES(name),version=VALUES(version),state=VALUES(state),body=VALUES(body),source_version=VALUES(source_version),updated_by=VALUES(updated_by)",
        );
        insert.build().execute(tx.connection()).await?;
    }

    for chunk in prepared.chunks(200) {
        let mut insert = sqlx::QueryBuilder::<sqlx::MySql>::new(
            "INSERT INTO knowledge_index_jobs(target_kind,object_id,version) ",
        );
        insert.push_values(chunk, |mut b, item| {
            b.push_bind("knowledge_entry")
                .push_bind(&item.id)
                .push_bind(item.version);
        });
        insert.push(
            " ON DUPLICATE KEY UPDATE \
             vector_attempts=IF(vector_state IN ('sending','unknown'),vector_attempts,0), \
             vector_error=IF(vector_state IN ('sending','unknown'),vector_error,NULL), \
             vector_receipt=IF(vector_state IN ('sending','unknown'),vector_receipt,NULL), \
             lease_until=IF(vector_state IN ('sending','unknown'),lease_until,NULL), \
             lease_epoch=lease_epoch+1,state='pending', \
             vector_state=IF(vector_state IN ('sending','unknown'),vector_state,'pending')",
        );
        insert.build().execute(tx.connection()).await?;
    }

    for chunk in prepared.chunks(500) {
        let mut del_stmt = sqlx::QueryBuilder::<sqlx::MySql>::new(
            "DELETE FROM knowledge_statements WHERE object_id IN (",
        );
        let mut keys = del_stmt.separated(",");
        for item in chunk {
            keys.push_bind(&item.id);
        }
        del_stmt.push(")");
        del_stmt.build().execute(tx.connection()).await?;

        let mut del_rel = sqlx::QueryBuilder::<sqlx::MySql>::new(
            "DELETE FROM knowledge_relations WHERE space_id=",
        );
        del_rel
            .push_bind(&ctx.space_id)
            .push(" AND subject_id IN (");
        let mut keys = del_rel.separated(",");
        for item in chunk {
            keys.push_bind(&item.id);
        }
        del_rel.push(")");
        del_rel.build().execute(tx.connection()).await?;
    }

    for chunk in statements.chunks(100) {
        let mut insert = sqlx::QueryBuilder::<sqlx::MySql>::new(
            "INSERT INTO knowledge_statements(object_id,version,statement_id,space_id,entry_path,layer,body) ",
        );
        insert.push_values(chunk, |mut b, item| {
            b.push_bind(&item.object_id)
                .push_bind(item.version)
                .push_bind(item.statement_id.as_deref())
                .push_bind(&ctx.space_id)
                .push_bind(item.entry_path.as_deref())
                .push_bind(item.layer)
                .push_bind(sqlx::types::Json(&item.body));
        });
        insert.build().execute(tx.connection()).await?;
    }

    for chunk in relations.chunks(100) {
        let mut insert = sqlx::QueryBuilder::<sqlx::MySql>::new(
            "INSERT INTO knowledge_relations(relation_id,space_id,subject_id,subject_version,predicate,target_kind,target_id,body) ",
        );
        insert.push_values(chunk, |mut b, item| {
            b.push_bind(item.relation_id.as_deref())
                .push_bind(&ctx.space_id)
                .push_bind(&item.subject_id)
                .push_bind(item.subject_version)
                .push_bind(item.predicate.as_deref())
                .push_bind(item.target_kind.as_deref())
                .push_bind(item.target_id.as_deref())
                .push_bind(sqlx::types::Json(&item.body));
        });
        insert.build().execute(tx.connection()).await?;
    }

    let dep_items: Vec<(
        &str,
        u64,
        &crate::modules::knowledge::dependency_index::ObjectDependencies,
    )> = prepared
        .iter()
        .map(|item| (item.id.as_str(), item.version, &item.dependencies))
        .collect();
    crate::modules::knowledge::dependency_index::persist_batch_in_tx(tx, ctx, &dep_items).await?;

    let revision_chunk = if retain_archive { 50 } else { 200 };
    let changed_paths: [&str; 1] = ["*"];
    for chunk in prepared.chunks(revision_chunk) {
        let mut insert = sqlx::QueryBuilder::<sqlx::MySql>::new(
            "INSERT INTO knowledge_revisions(object_id,version,updated_by,fingerprint,changed_paths,archived_body) ",
        );
        insert.push_values(chunk, |mut b, item| {
            b.push_bind(&item.id)
                .push_bind(item.version)
                .push_bind(&ctx.user_id)
                .push_bind(&item.fingerprint)
                .push_bind(sqlx::types::Json(&changed_paths[..]))
                .push_bind(retain_archive.then_some(sqlx::types::Json(&item.persisted)));
        });
        insert.push(
            " ON DUPLICATE KEY UPDATE updated_by=VALUES(updated_by),fingerprint=VALUES(fingerprint),changed_paths=VALUES(changed_paths),archived_body=COALESCE(knowledge_revisions.archived_body,VALUES(archived_body))",
        );
        insert.build().execute(tx.connection()).await?;
    }

    Ok((
        prepared.into_iter().map(|item| item.returned).collect(),
        missing_fp_rows,
    ))
}

// 启动重放归属登记的轻量头查询：只取 id/kind 与字段的 related_ids，不搬运整份 body 或执行投影。
pub async fn ownership_heads_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
) -> Result<Vec<(String, String, Vec<String>)>> {
    let rows = sqlx::query(
        "SELECT id,kind,IF(kind='field',JSON_EXTRACT(body,'$.related_ids'),NULL) AS related_ids \
         FROM knowledge_objects FORCE INDEX(PRIMARY) \
         WHERE space_id=? AND state<>'deleted' ORDER BY id",
    )
    .bind(&ctx.space_id)
    .fetch_all(tx.connection())
    .await?;
    rows.into_iter()
        .map(|row| {
            let related = match row.try_get::<Option<sqlx::types::Json<Value>>, _>("related_ids")? {
                None => Vec::new(),
                Some(value) => value
                    .0
                    .as_array()
                    .ok_or_else(|| Error::new("invalid_state"))?
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect(),
            };
            Ok((row.try_get("id")?, row.try_get("kind")?, related))
        })
        .collect()
}
