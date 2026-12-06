use crate::{
    live_changes::Change,
    persistence::{AppTx, receipts::Operation},
    types::{AccessContext, Error, Result, epoch},
};
use serde_json::{Value, json};
use sqlx::{MySqlPool, Row};

pub struct SessionIdentity {
    pub user_id: String,
    pub space_id: String,
    pub remaining_ms: u64,
}

pub async fn resolve_session(
    pool: &MySqlPool,
    token_hash: &str,
) -> Result<Option<SessionIdentity>> {
    let identity = sqlx::query_as::<_, (String, String, i64)>(
        "SELECT user_id,space_id,TIMESTAMPDIFF(MICROSECOND,UTC_TIMESTAMP(3),expires_at) DIV 1000 \
         FROM user_sessions WHERE id=? AND revoked_at IS NULL AND expires_at>UTC_TIMESTAMP(3)",
    )
    .bind(token_hash)
    .fetch_optional(pool)
    .await?;
    Ok(
        identity.map(|(user_id, space_id, remaining_ms)| SessionIdentity {
            user_id,
            space_id,
            remaining_ms: remaining_ms as u64,
        }),
    )
}

pub async fn prune_sessions(pool: &MySqlPool) -> Result<bool> {
    let deleted = sqlx::query(
        "DELETE FROM user_sessions WHERE expires_at<=UTC_TIMESTAMP(3) OR revoked_at IS NOT NULL \
         ORDER BY expires_at,id LIMIT 500",
    )
    .execute(pool)
    .await?;
    Ok(deleted.rows_affected() == 500)
}

// 会话令牌摘要入库；过期与吊销在读取侧统一判定，登录态不复活。
pub async fn create_session_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    token_hash: &str,
    ttl_seconds: i64,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO user_sessions(id,user_id,space_id,expires_at) \
         VALUES(?,?,?,TIMESTAMPADD(SECOND,?,UTC_TIMESTAMP(3)))",
    )
    .bind(token_hash)
    .bind(&ctx.user_id)
    .bind(&ctx.space_id)
    .bind(ttl_seconds)
    .execute(tx.connection())
    .await?;
    Ok(())
}
pub async fn revoke_session_in_tx(tx: &mut AppTx<'_>, token_hash: &str) -> Result<()> {
    sqlx::query(
        "UPDATE user_sessions SET revoked_at=UTC_TIMESTAMP(3) WHERE id=? AND revoked_at IS NULL",
    )
    .bind(token_hash)
    .execute(tx.connection())
    .await?;
    tx.notify(Change::SessionRevoked {
        session_hash: token_hash.to_owned(),
    });
    Ok(())
}

pub async fn can_create_in_tx(tx: &mut AppTx<'_>, ctx: &AccessContext) -> Result<bool> {
    // 锁住一个当前有效的表维护关系，创建与该关系撤回按事务先后生效。
    read_can_create_in_tx(tx, ctx, true).await
}

pub async fn can_create_snapshot_in_tx(tx: &mut AppTx<'_>, ctx: &AccessContext) -> Result<bool> {
    // 展示只读取已提交资格；实际创建仍须调用带锁的当前授权检查。
    read_can_create_in_tx(tx, ctx, false).await
}

pub async fn has_maintenance_snapshot_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
) -> Result<bool> {
    // 独立对象负责人可能已失去表维护关系，不能用创建资格代替维护身份。
    Ok(sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM semantic_ownership WHERE space_id=? AND maintainer_id=? AND authority_id=object_id)")
        .bind(&ctx.space_id).bind(&ctx.user_id).fetch_one(tx.connection()).await?)
}

async fn read_can_create_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    lock_authorization: bool,
) -> Result<bool> {
    if super::is_super_maintainer(ctx)? {
        return Ok(true);
    }
    let mut sql = sqlx::QueryBuilder::<sqlx::MySql>::new(
        "SELECT object_id FROM semantic_ownership WHERE space_id=",
    );
    sql.push_bind(&ctx.space_id)
        .push(" AND source='datasight' AND maintainer_id=")
        .push_bind(&ctx.user_id)
        .push(" AND authority_id=object_id ORDER BY object_id LIMIT 1");
    if lock_authorization {
        sql.push(" FOR SHARE");
    }
    let table: Option<String> = sql
        .build_query_scalar()
        .fetch_optional(tx.connection())
        .await?;
    Ok(table.is_some())
}

pub async fn register_creator_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    object: &str,
) -> Result<()> {
    // 仅首次创建登记。重放旧创建请求不能覆盖之后的转交或撤销。
    sqlx::query("INSERT IGNORE INTO semantic_ownership(space_id,object_id,authority_id,maintainer_id,source,updated_by) VALUES(?,?,?,?,'creator',?)")
        .bind(&ctx.space_id).bind(object).bind(object).bind(&ctx.user_id).bind(&ctx.user_id).execute(tx.connection()).await?;
    Ok(())
}

pub async fn register_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    object: &str,
    authority: &str,
    source: &str,
) -> Result<()> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM semantic_ownership WHERE space_id=? AND object_id=?)",
    )
    .bind(&ctx.space_id)
    .bind(object)
    .fetch_one(tx.connection())
    .await?;
    if exists {
        return Ok(());
    }
    sqlx::query("INSERT IGNORE INTO semantic_ownership(space_id,object_id,authority_id,source,updated_by) VALUES(?,?,?,?,?)")
        .bind(&ctx.space_id).bind(object).bind(authority).bind(source).bind(&ctx.user_id).execute(tx.connection()).await?;
    Ok(())
}
// 启动登记的批量幂等写入：与register_in_tx同语义，仅首次创建生效，不覆盖已有归属。
pub async fn register_batch_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    rows: &[(String, String, &'static str)],
) -> Result<()> {
    for chunk in rows.chunks(500) {
        let mut query = sqlx::QueryBuilder::<sqlx::MySql>::new(
            "INSERT IGNORE INTO semantic_ownership(space_id,object_id,authority_id,source,updated_by) VALUES ",
        );
        let mut first = true;
        for (object, authority, source) in chunk {
            if !first {
                query.push(",");
            }
            first = false;
            query
                .push("(")
                .push_bind(&ctx.space_id)
                .push(",")
                .push_bind(object)
                .push(",")
                .push_bind(authority)
                .push(",")
                .push_bind(*source)
                .push(",")
                .push_bind(&ctx.user_id)
                .push(")");
        }
        query.build().execute(tx.connection()).await?;
    }
    Ok(())
}

pub async fn maintenance_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    object: &str,
) -> Result<Value> {
    // 授权和正式保存处于同一事务；负责人同步或撤销需等待此共享锁释放。
    read_maintenance_in_tx(tx, ctx, object, true).await
}

pub async fn maintenance_snapshot_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    object: &str,
) -> Result<Value> {
    // 页面列表按知识对象排序，不持有跨表授权锁；修改动作必须另行当前读授权。
    read_maintenance_in_tx(tx, ctx, object, false).await
}

// 列表与检索的批量只读归属快照：与 maintenance_snapshot_in_tx 同语义且同事务内实时读取，
// 绝不跨请求缓存；任一请求对象缺少归属记录时立即返回 not_available，保持 fail-fast。
pub async fn maintenance_snapshots_batch_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    objects: &[&str],
) -> Result<std::collections::HashMap<String, Value>> {
    let mut unique: Vec<&str> = Vec::with_capacity(objects.len());
    let mut seen = std::collections::HashSet::with_capacity(objects.len());
    for &object in objects {
        if seen.insert(object) {
            unique.push(object);
        }
    }
    let mut snapshots = std::collections::HashMap::with_capacity(unique.len());
    if unique.is_empty() {
        return Ok(snapshots);
    }
    let admin = super::is_super_maintainer(ctx)?;
    for chunk in unique.chunks(200) {
        let mut sql = sqlx::QueryBuilder::<sqlx::MySql>::new(
            "SELECT b.object_id,b.authority_id,o.maintainer_id,o.source,o.version \
             FROM semantic_ownership b \
             JOIN semantic_ownership o ON o.space_id=b.space_id AND o.object_id=b.authority_id \
             WHERE b.space_id=",
        );
        sql.push_bind(&ctx.space_id).push(" AND b.object_id IN (");
        let mut ids = sql.separated(",");
        for object in chunk {
            ids.push_bind(*object);
        }
        sql.push(")");
        for row in sql.build().fetch_all(tx.connection()).await? {
            let object_id: String = row.try_get("object_id")?;
            let owner: Option<String> = row.try_get("maintainer_id")?;
            let source: String = row.try_get("source")?;
            let authority: String = row.try_get("authority_id")?;
            let version: u64 = row.try_get("version")?;
            let can_edit = admin || owner.as_deref() == Some(ctx.user_id.as_str());
            let can_assign = admin && source != "datasight" && authority == object_id;
            snapshots.insert(
                object_id,
                json!({
                    "authority_id": authority,
                    "maintainer_id": owner,
                    "source": source,
                    "version": version.to_string(),
                    "can_edit": can_edit,
                    "can_assign": can_assign,
                }),
            );
        }
    }
    if snapshots.len() != unique.len() {
        return Err(Error::new("not_available"));
    }
    Ok(snapshots)
}

async fn read_maintenance_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    object: &str,
    lock_authorization: bool,
) -> Result<Value> {
    let mut sql = sqlx::QueryBuilder::<sqlx::MySql>::new(
        "SELECT b.authority_id,o.maintainer_id,o.source,o.version FROM semantic_ownership b JOIN semantic_ownership o ON o.space_id=b.space_id AND o.object_id=b.authority_id WHERE b.space_id=",
    );
    sql.push_bind(&ctx.space_id)
        .push(" AND b.object_id=")
        .push_bind(object);
    if lock_authorization {
        sql.push(" FOR SHARE");
    }
    let row = sql
        .build()
        .fetch_optional(tx.connection())
        .await?
        .ok_or(Error::new("not_available"))?;
    let owner: Option<String> = row.get("maintainer_id");
    let source: String = row.get("source");
    let authority: String = row.get("authority_id");
    let admin = super::is_super_maintainer(ctx)?;
    Ok(
        json!({"authority_id":authority,"maintainer_id":owner,"source":source,"version":row.get::<u64,_>("version").to_string(),"can_edit":admin || owner.as_deref()==Some(ctx.user_id.as_str()),"can_assign":admin && source!="datasight" && authority==object}),
    )
}

pub async fn authorize_semantic_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    object: &str,
) -> Result<()> {
    if maintenance_in_tx(tx, ctx, object).await?["can_edit"] != true {
        return Err(Error::new("forbidden"));
    }
    Ok(())
}

pub async fn maintainable_ids_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
) -> Result<Vec<String>> {
    Ok(sqlx::query_scalar("SELECT b.object_id FROM semantic_ownership b JOIN semantic_ownership o ON o.space_id=b.space_id AND o.object_id=b.authority_id WHERE b.space_id=? AND o.maintainer_id=? ORDER BY b.object_id")
        .bind(&ctx.space_id).bind(&ctx.user_id).fetch_all(tx.connection()).await?)
}

pub async fn sync_maintainer_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    object: &str,
    owner: Option<&str>,
) -> Result<()> {
    sqlx::query("UPDATE semantic_ownership SET version=version+1,maintainer_id=?,updated_by='datasight' WHERE space_id=? AND object_id=? AND authority_id=object_id AND source='datasight' AND NOT (maintainer_id <=> ?)")
        .bind(owner).bind(&ctx.space_id).bind(object).bind(owner).execute(tx.connection()).await?;
    Ok(())
}

pub async fn assign_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    object: &str,
    input: &Value,
) -> Result<Value> {
    super::authorize_maintainer(ctx)?;
    let row=sqlx::query("SELECT authority_id,source,version FROM semantic_ownership WHERE space_id=? AND object_id=? FOR UPDATE")
        .bind(&ctx.space_id).bind(object).fetch_optional(tx.connection()).await?.ok_or(Error::new("not_available"))?;
    if row.get::<String, _>("source") == "datasight"
        || row.get::<String, _>("authority_id") != object
    {
        return Err(Error::new("forbidden"));
    }
    let key = input["operation_id"]
        .as_str()
        .ok_or(Error::new("invalid_input"))?;
    let operation = Operation::new(ctx, "semantic_owner", key, &json!([object, input]));
    operation.execute(tx, async |tx| {
        if row.get::<u64, _>("version") != epoch(input["expected_version"].as_str().unwrap_or(""))? {
            return Err(Error::new("version_conflict"));
        }
        sqlx::query("UPDATE semantic_ownership SET maintainer_id=?,source='system',version=version+1,updated_by=? WHERE space_id=? AND object_id=?")
            .bind(input["maintainer_id"].as_str()).bind(&ctx.user_id).bind(&ctx.space_id).bind(object).execute(tx.connection()).await?;
        maintenance_in_tx(tx, ctx, object).await
    }).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn maintenance_snapshots_batch_matches_single_and_fails_on_missing() {
        let Ok(url) = std::env::var("DATA_AGENT_DATABASE_URL") else {
            return;
        };
        assert!(url.contains("/data_agent_test_") || url.contains("/data_agent_trial_"));
        let pool = crate::persistence::connect(&url).await.unwrap();
        let space = "batch-access-parity";
        let ctx = AccessContext {
            user_id: "bob".into(),
            space_id: space.into(),
            request_id: "batch-access-parity".into(),
            table_access: None,
        };
        let mut tx = AppTx::begin(&pool).await.unwrap();
        sqlx::query("DELETE FROM semantic_ownership WHERE space_id=?")
            .bind(space)
            .execute(tx.connection())
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO semantic_ownership(space_id,object_id,authority_id,maintainer_id,source,version,updated_by) VALUES \
             (?,'tbl-1','tbl-1','bob','datasight',3,'datasight'),\
             (?,'fld-1','tbl-1',NULL,'datasight',1,'datasight'),\
             (?,'doc-1','doc-1','carol','creator',2,'carol')",
        )
        .bind(space)
        .bind(space)
        .bind(space)
        .execute(tx.connection())
        .await
        .unwrap();
        let batch =
            maintenance_snapshots_batch_in_tx(&mut tx, &ctx, &["tbl-1", "fld-1", "doc-1", "fld-1"])
                .await
                .unwrap();
        for id in ["tbl-1", "fld-1", "doc-1"] {
            let single = maintenance_snapshot_in_tx(&mut tx, &ctx, id).await.unwrap();
            assert_eq!(batch[id], single, "批量快照须与单查一致: {id}");
        }
        let missing = maintenance_snapshots_batch_in_tx(&mut tx, &ctx, &["tbl-1", "missing-obj"])
            .await
            .unwrap_err();
        assert_eq!(missing.code, "not_available");
        drop(tx);
    }
}
