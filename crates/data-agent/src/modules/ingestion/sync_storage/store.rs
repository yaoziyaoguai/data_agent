use crate::{
    persistence::AppTx,
    types::{AccessContext, Error, Result, fingerprint},
};
use serde_json::json;
use sqlx::Row;

pub struct SyntheticSourceChanges {
    pub changed: Vec<(String, u64)>,
    pub catalog: String,
    pub previous_catalog: Option<String>,
}

struct SyncRow {
    source: String,
    body: String,
    fp: String,
    version: u64,
    content_changed: bool,
}

// 批量同步内置合成资料包：保留 source_sync_locks 串行与 source_heads ORDER BY id FOR UPDATE 锁序，
// 将逐来源 5 条 SQL 合并为按批写入，同时完整保留版本、指纹、变更前快照与可选归档正文语义。
pub async fn sync_sources_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
) -> Result<SyntheticSourceChanges> {
    let space = &ctx.space_id;
    let retain_archive = crate::types::retain_public_content_archives()?;
    sqlx::query(
        "INSERT INTO source_sync_locks(space_id) VALUES(?) ON DUPLICATE KEY UPDATE space_id=VALUES(space_id)",
    )
    .bind(space)
    .execute(tx.connection())
    .await?;
    let heads = sqlx::query(
        "SELECT id,version,fingerprint FROM source_heads WHERE space_id=? ORDER BY id FOR UPDATE",
    )
    .bind(space)
    .fetch_all(tx.connection())
    .await?;
    let existing: std::collections::HashMap<String, (u64, String)> = heads
        .iter()
        .map(|r| {
            (
                r.get::<String, _>("id"),
                (
                    r.get::<u64, _>("version"),
                    r.get::<String, _>("fingerprint"),
                ),
            )
        })
        .collect();
    let sources = super::synthetic_sources()?;
    let mut changes = SyntheticSourceChanges {
        changed: Vec::new(),
        catalog: String::new(),
        previous_catalog: None,
    };
    let mut prepared = Vec::with_capacity(sources.len());
    for (source, body) in sources {
        let fp = fingerprint(&json!(body));
        let old = existing.get(&source);
        let actual = old.map_or(0, |(v, _)| *v);
        let content_changed = old.is_none_or(|(_, old_fp)| *old_fp != fp);
        let version = actual + u64::from(content_changed);
        if source == "semantic-catalog" {
            changes.catalog = body.clone();
            if content_changed && actual > 0 {
                // 持同一来源锁取更新前正文；不能在同步前读出另一份旧快照。
                changes.previous_catalog = Some(
                    super::store::read_source_in_tx(tx, ctx, &source, actual).await?["body"]
                        .as_str()
                        .ok_or(Error::new("source_unavailable"))?
                        .to_owned(),
                );
            }
        }
        if content_changed {
            changes.changed.push((source.clone(), version));
        }
        prepared.push(SyncRow {
            source,
            body,
            fp,
            version,
            content_changed,
        });
    }
    let changed_rows: Vec<&SyncRow> = prepared.iter().filter(|row| row.content_changed).collect();
    if !changed_rows.is_empty() {
        let mut head_sql = sqlx::QueryBuilder::<sqlx::MySql>::new(
            "INSERT INTO source_heads(id,space_id,version,fingerprint) VALUES ",
        );
        for (idx, row) in changed_rows.iter().enumerate() {
            if idx > 0 {
                head_sql.push(",");
            }
            head_sql
                .push("(")
                .push_bind(&row.source)
                .push(",")
                .push_bind(space)
                .push(",")
                .push_bind(row.version)
                .push(",")
                .push_bind(&row.fp)
                .push(")");
        }
        head_sql.push(
            " ON DUPLICATE KEY UPDATE version=VALUES(version),fingerprint=VALUES(fingerprint)",
        );
        head_sql.build().execute(tx.connection()).await?;
    }
    for chunk in prepared.chunks(6) {
        let mut cur_sql = sqlx::QueryBuilder::<sqlx::MySql>::new(
            "INSERT INTO source_current(source_id,space_id,adapter_id,source_kind,namespace,external_id,revision,body,complete,metadata,content_fingerprint,explanation_fingerprint,comparison_method,parsed,observed_metadata) VALUES ",
        );
        for (idx, row) in chunk.iter().enumerate() {
            if idx > 0 {
                cur_sql.push(",");
            }
            cur_sql
                .push("(")
                .push_bind(&row.source)
                .push(",")
                .push_bind(space)
                .push(",'synthetic','table','fixtures',")
                .push_bind(&row.source)
                .push(",")
                .push_bind(row.version)
                .push(",")
                .push_bind(&row.body)
                .push(",1,JSON_OBJECT(),")
                .push_bind(&row.fp)
                .push(",")
                .push_bind(&row.fp)
                .push(",'raw_v1',0,JSON_OBJECT())");
        }
        cur_sql.push(
            " ON DUPLICATE KEY UPDATE revision=VALUES(revision),body=VALUES(body),complete=VALUES(complete),metadata=VALUES(metadata),content_fingerprint=VALUES(content_fingerprint),explanation_fingerprint=VALUES(explanation_fingerprint),comparison_method=VALUES(comparison_method),parsed=VALUES(parsed)",
        );
        cur_sql.build().execute(tx.connection()).await?;
    }
    for chunk in changed_rows.chunks(6) {
        let mut rev_sql = sqlx::QueryBuilder::<sqlx::MySql>::new(
            "INSERT INTO source_revisions(source_id,version,body,updated_by,content_fingerprint,explanation_fingerprint,comparison_method,parsed,complete) VALUES ",
        );
        for (idx, row) in chunk.iter().enumerate() {
            if idx > 0 {
                rev_sql.push(",");
            }
            rev_sql
                .push("(")
                .push_bind(&row.source)
                .push(",")
                .push_bind(row.version)
                .push(",")
                .push_bind(retain_archive.then_some(row.body.as_str()))
                .push(",")
                .push_bind(&ctx.user_id)
                .push(",")
                .push_bind(&row.fp)
                .push(",")
                .push_bind(&row.fp)
                .push(",'raw_v1',0,1)");
        }
        rev_sql.push(
            " ON DUPLICATE KEY UPDATE body=COALESCE(source_revisions.body,VALUES(body)),updated_by=VALUES(updated_by),content_fingerprint=VALUES(content_fingerprint),explanation_fingerprint=VALUES(explanation_fingerprint),comparison_method=VALUES(comparison_method),parsed=VALUES(parsed),complete=VALUES(complete)",
        );
        rev_sql.build().execute(tx.connection()).await?;
    }
    Ok(changes)
}
