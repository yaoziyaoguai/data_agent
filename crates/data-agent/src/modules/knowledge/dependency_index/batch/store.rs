use super::{DependencyRow, ObjectDependencies, content_fingerprint, platform_content_fingerprint};
use crate::{
    persistence::AppTx,
    types::{AccessContext, Result},
};
use serde_json::Value;
use sqlx::Row;
use std::collections::{HashMap, HashSet};

fn placeholders(items: usize, columns: usize) -> String {
    if columns == 1 {
        return vec!["?"; items].join(",");
    }
    std::iter::repeat_n(format!("({})", vec!["?"; columns].join(",")), items)
        .collect::<Vec<_>>()
        .join(",")
}

// 批量落库多个 (owner, version) 的依赖行与映射状态，保持与单对象 persist_in_tx 完全一致的重建语义。
pub async fn persist_batch_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    items: &[(&str, u64, &ObjectDependencies)],
) -> Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    for chunk in items.chunks(200) {
        let tuple_list = placeholders(chunk.len(), 2);
        let mut del_deps = sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM knowledge_dependencies WHERE (owner_id,owner_version) IN ({tuple_list})"
        )));
        let mut del_states = sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM knowledge_dependency_states WHERE (owner_id,owner_version) IN ({tuple_list})"
        )));
        for (owner_id, version, _) in chunk {
            del_deps = del_deps.bind(*owner_id).bind(*version);
            del_states = del_states.bind(*owner_id).bind(*version);
        }
        del_deps.execute(tx.connection()).await?;
        del_states.execute(tx.connection()).await?;
    }
    let all_rows: Vec<&DependencyRow> = items
        .iter()
        .flat_map(|(_, _, indexed)| indexed.rows.iter())
        .collect();
    for chunk in all_rows.chunks(200) {
        let mut insert = sqlx::QueryBuilder::<sqlx::MySql>::new(
            "INSERT IGNORE INTO knowledge_dependencies(owner_id,owner_version,space_id,entry_path,layer,purpose,role,effective,target_kind,target_id,target_revision,target_path,target_fingerprint) ",
        );
        insert.push_values(chunk, |mut b, row| {
            b.push_bind(&row.owner_id)
                .push_bind(row.owner_version)
                .push_bind(&ctx.space_id)
                .push_bind(&row.entry_path)
                .push_bind(&row.layer)
                .push_bind(&row.purpose)
                .push_bind(&row.role)
                .push_bind(row.effective)
                .push_bind(&row.target_kind)
                .push_bind(&row.target_id)
                .push_bind(row.target_revision)
                .push_bind(&row.target_path)
                .push_bind(&row.target_fingerprint);
        });
        insert.build().execute(tx.connection()).await?;
    }
    for chunk in items.chunks(200) {
        let mut insert = sqlx::QueryBuilder::<sqlx::MySql>::new(
            "INSERT INTO knowledge_dependency_states(owner_id,owner_version,space_id,mapping_state) ",
        );
        insert.push_values(chunk, |mut b, (owner_id, version, indexed)| {
            b.push_bind(*owner_id)
                .push_bind(*version)
                .push_bind(&ctx.space_id)
                .push_bind(if indexed.complete {
                    "complete"
                } else {
                    "unknown"
                });
        });
        insert.build().execute(tx.connection()).await?;
    }
    Ok(())
}

// 批量补记目标内容指纹：相同 (target_kind,target_id,target_revision,target_path) 只计算一次摘要，
// 避免对同一份大 DDL/ETL/文档重复克隆与 SHA-256；更新按主键批量 JOIN 执行。
pub async fn write_target_fingerprints_batch_in_tx(
    tx: &mut AppTx<'_>,
    rows: &[DependencyRow],
    platform_bodies: &HashMap<(String, u64), String>,
) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let mut seen = HashSet::new();
    let mut object_pairs: Vec<(&str, u64)> = Vec::new();
    for row in rows {
        if row.target_kind != "platform"
            && seen.insert((row.target_id.as_str(), row.target_revision))
        {
            object_pairs.push((row.target_id.as_str(), row.target_revision));
        }
    }
    let mut object_contents: HashMap<(String, u64), Value> = HashMap::new();
    for chunk in object_pairs.chunks(200) {
        let tuple_list = placeholders(chunk.len(), 2);
        let mut query = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT id AS object_id,version,body FROM knowledge_objects WHERE (id,version) IN ({tuple_list}) \
             UNION ALL SELECT v.object_id,v.version,v.archived_body FROM knowledge_revisions v \
             WHERE (v.object_id,v.version) IN ({tuple_list}) AND v.archived_body IS NOT NULL AND NOT EXISTS \
             (SELECT 1 FROM knowledge_objects k WHERE k.id=v.object_id AND k.version=v.version)"
        )));
        for _ in 0..2 {
            for (id, revision) in chunk {
                query = query.bind(*id).bind(*revision);
            }
        }
        for record in query.fetch_all(tx.connection()).await? {
            object_contents.insert(
                (
                    record.get::<String, _>("object_id"),
                    record.get::<u64, _>("version"),
                ),
                record.get::<sqlx::types::Json<Value>, _>("body").0,
            );
        }
    }
    let mut platform_fps: HashMap<(&str, u64), String> = HashMap::new();
    let mut object_fps: HashMap<(&str, &str, u64, &str), String> = HashMap::new();
    let mut updates: Vec<(&DependencyRow, String)> = Vec::with_capacity(rows.len());
    for row in rows {
        let fp = if row.target_kind == "platform" {
            if let Some(cached) = platform_fps.get(&(row.target_id.as_str(), row.target_revision)) {
                Some(cached.clone())
            } else {
                platform_bodies
                    .get(&(row.target_id.clone(), row.target_revision))
                    .map(|body| {
                        let computed = platform_content_fingerprint(body);
                        platform_fps.insert(
                            (row.target_id.as_str(), row.target_revision),
                            computed.clone(),
                        );
                        computed
                    })
            }
        } else {
            let key = (
                row.target_kind.as_str(),
                row.target_id.as_str(),
                row.target_revision,
                row.target_path.as_str(),
            );
            if let Some(cached) = object_fps.get(&key) {
                Some(cached.clone())
            } else {
                object_contents
                    .get(&(row.target_id.clone(), row.target_revision))
                    .map(|body| {
                        let computed =
                            content_fingerprint(&row.target_kind, body, &row.target_path);
                        object_fps.insert(key, computed.clone());
                        computed
                    })
            }
        };
        if let Some(fingerprint) = fp {
            updates.push((row, fingerprint));
        }
    }
    for chunk in updates.chunks(80) {
        if chunk.len() == 1 {
            let (row, fingerprint) = &chunk[0];
            sqlx::query(
                "UPDATE knowledge_dependencies SET target_fingerprint=? WHERE owner_id=? AND owner_version=? AND entry_path=? AND layer=? AND purpose=? AND role=? AND target_kind=? AND target_id=? AND target_revision=? AND target_path=?",
            )
            .bind(fingerprint)
            .bind(&row.owner_id)
            .bind(row.owner_version)
            .bind(&row.entry_path)
            .bind(&row.layer)
            .bind(&row.purpose)
            .bind(&row.role)
            .bind(&row.target_kind)
            .bind(&row.target_id)
            .bind(row.target_revision)
            .bind(&row.target_path)
            .execute(tx.connection())
            .await?;
            continue;
        }
        let mut sql =
            sqlx::QueryBuilder::<sqlx::MySql>::new("UPDATE knowledge_dependencies d JOIN (");
        for (index, (row, fingerprint)) in chunk.iter().enumerate() {
            if index == 0 {
                sql.push("SELECT ")
                    .push_bind(&row.owner_id)
                    .push(" AS owner_id,CAST(")
                    .push_bind(row.owner_version)
                    .push(" AS UNSIGNED) AS owner_version,")
                    .push_bind(&row.entry_path)
                    .push(" AS entry_path,")
                    .push_bind(&row.layer)
                    .push(" AS layer,")
                    .push_bind(&row.purpose)
                    .push(" AS purpose,")
                    .push_bind(&row.role)
                    .push(" AS role,")
                    .push_bind(&row.target_kind)
                    .push(" AS target_kind,")
                    .push_bind(&row.target_id)
                    .push(" AS target_id,CAST(")
                    .push_bind(row.target_revision)
                    .push(" AS UNSIGNED) AS target_revision,")
                    .push_bind(&row.target_path)
                    .push(" AS target_path,")
                    .push_bind(fingerprint)
                    .push(" AS fp");
            } else {
                sql.push(" UNION ALL SELECT ")
                    .push_bind(&row.owner_id)
                    .push(",CAST(")
                    .push_bind(row.owner_version)
                    .push(" AS UNSIGNED),")
                    .push_bind(&row.entry_path)
                    .push(",")
                    .push_bind(&row.layer)
                    .push(",")
                    .push_bind(&row.purpose)
                    .push(",")
                    .push_bind(&row.role)
                    .push(",")
                    .push_bind(&row.target_kind)
                    .push(",")
                    .push_bind(&row.target_id)
                    .push(",CAST(")
                    .push_bind(row.target_revision)
                    .push(" AS UNSIGNED),")
                    .push_bind(&row.target_path)
                    .push(",")
                    .push_bind(fingerprint);
            }
        }
        sql.push(
            ") u ON d.owner_id=u.owner_id AND d.owner_version=u.owner_version \
             AND d.entry_path=u.entry_path AND d.layer=u.layer \
             AND d.purpose=u.purpose AND d.role=u.role \
             AND d.target_kind=u.target_kind AND d.target_id=u.target_id \
             AND d.target_revision=u.target_revision AND d.target_path=u.target_path \
             SET d.target_fingerprint=u.fp",
        );
        sql.build().execute(tx.connection()).await?;
    }
    Ok(())
}

// 批量存在性判定：返回给定 (target_kind, target_id) 集合中存在有效依赖者的目标集合。
pub async fn dependents_exist_batch_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    targets: &[(&str, &str)],
) -> Result<HashSet<(String, String)>> {
    let mut result = HashSet::new();
    let mut unique: Vec<(&str, &str)> = Vec::new();
    let mut seen = HashSet::new();
    for &(kind, id) in targets {
        let target_kind = if kind == "document" {
            "document"
        } else {
            "knowledge"
        };
        if seen.insert((target_kind, id)) {
            unique.push((target_kind, id));
        }
    }
    for chunk in unique.chunks(200) {
        let tuple_list = placeholders(chunk.len(), 2);
        let mut query = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT DISTINCT target_kind,target_id FROM knowledge_dependencies \
             WHERE space_id=? AND effective=1 AND (target_kind,target_id) IN ({tuple_list})"
        )))
        .bind(&ctx.space_id);
        for (target_kind, id) in chunk {
            query = query.bind(*target_kind).bind(*id);
        }
        for row in query.fetch_all(tx.connection()).await? {
            result.insert((
                row.get::<String, _>("target_kind"),
                row.get::<String, _>("target_id"),
            ));
        }
    }
    Ok(result)
}
