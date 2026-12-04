use crate::{
    modules::{access, knowledge},
    persistence::AppTx,
    types::{AccessContext, Error, Result, epoch, id},
};
use serde_json::{Value, json};
use sqlx::MySqlPool;

pub async fn read_access(pool: &MySqlPool, ctx: &AccessContext) -> Result<Value> {
    let mut tx = AppTx::begin(pool).await?;
    let can_admin = access::is_super_maintainer(ctx)?;
    let can_create = access::can_create_snapshot_in_tx(&mut tx, ctx).await?;
    let highest_role = if can_admin {
        "super_maintainer"
    } else if can_create || access::has_maintenance_snapshot_in_tx(&mut tx, ctx).await? {
        "maintainer"
    } else {
        "user"
    };
    let result = json!({"can_admin":can_admin,"can_create":can_create,"highest_role":highest_role});
    tx.commit().await?;
    Ok(result)
}
pub fn list_members(ctx: &AccessContext, members: &access::SpaceMembers) -> Result<Value> {
    access::authorize_maintainer(ctx)?;
    Ok(json!({"user_ids":members.user_ids(ctx)?}))
}

pub async fn register_object_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    object: &Value,
) -> Result<()> {
    let object_id = object["id"].as_str().ok_or(Error::new("invalid_input"))?;
    let mut authority = object_id.to_owned();
    if object["kind"] == "field" {
        for related in object["related_ids"].as_array().into_iter().flatten() {
            if let Some(parent) = related.as_str() {
                match knowledge::read_in_tx(tx, ctx, parent, None, true).await {
                    Ok(table) if table["kind"] == "table" => {
                        authority = parent.to_owned();
                        break;
                    }
                    Ok(_) => {}
                    Err(e) if e.code == "not_available" => {}
                    Err(e) => return Err(e),
                }
            }
        }
    }
    let source = if object["kind"] == "table" || object["kind"] == "field" {
        "datasight"
    } else {
        "system"
    };
    access::register_in_tx(tx, ctx, object_id, &authority, source).await
}
// 启动重放登记的批量路径：field→table归属先一次性解析（state<>'deleted'同
// read_in_tx(manage=true)），再单条幂等INSERT IGNORE写入全部对象；
// 逐对象语义与register_object_in_tx一致：仅首次创建生效，与列表顺序无关。
pub async fn register_objects_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    objects: &[Value],
) -> Result<()> {
    let mut related: Vec<String> = vec![];
    for object in objects {
        if object["kind"] == "field" {
            for id in object["related_ids"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                related.push(id.to_owned());
            }
        }
    }
    related.sort();
    related.dedup();
    let tables = knowledge::live_table_ids_in_tx(tx, ctx, &related).await?;
    let mut rows: Vec<(String, String, &'static str)> = vec![];
    for object in objects {
        let object_id = object["id"].as_str().ok_or(Error::new("invalid_input"))?;
        let mut authority = object_id.to_owned();
        if object["kind"] == "field" {
            for related in object["related_ids"].as_array().into_iter().flatten() {
                if let Some(parent) = related.as_str()
                    && tables.contains(parent)
                {
                    authority = parent.to_owned();
                    break;
                }
            }
        }
        let source = if object["kind"] == "table" || object["kind"] == "field" {
            "datasight"
        } else {
            "system"
        };
        rows.push((object_id.to_owned(), authority, source));
    }
    access::register_batch_in_tx(tx, ctx, &rows).await
}
pub async fn decorate_in_tx(tx: &mut AppTx<'_>, ctx: &AccessContext, v: &mut Value) -> Result<()> {
    v["maintenance"] = access::maintenance_in_tx(tx, ctx, v["id"].as_str().unwrap_or("")).await?;
    Ok(())
}
pub async fn assign(
    pool: &MySqlPool,
    ctx: &AccessContext,
    object: &str,
    input: Value,
    members: &access::SpaceMembers,
) -> Result<Value> {
    access::authorize_maintainer(ctx)?;
    members.require_member(ctx, input["maintainer_id"].as_str())?;
    let mut tx = AppTx::begin(pool).await?;
    knowledge::read_in_tx(&mut tx, ctx, object, None, true).await?;
    let v = access::assign_in_tx(&mut tx, ctx, object, &input).await?;
    tx.notify(crate::live_changes::Change::Catalog {
        space_id: ctx.space_id.clone(),
    });
    tx.commit().await?;
    Ok(v)
}
pub async fn draft(pool: &MySqlPool, ctx: &AccessContext, input: Value) -> Result<Value> {
    let mut tx = AppTx::begin(pool).await?;
    let command = json!({"action":"draft","input":input});
    let v = if let Some(v) = knowledge::corrections::begin_in_tx(&mut tx, ctx, &command).await? {
        // 私人草稿幂等重放与列表同口径：仅核平台表读权，保留停用文档下本人草稿可见性。
        let object = v["object_id"]
            .as_str()
            .ok_or(Error::new("invalid_evidence"))?;
        knowledge::check_read_access_in_tx(&mut tx, ctx, object).await?;
        for ev in v["evidence"]
            .as_array()
            .ok_or(Error::new("invalid_evidence"))?
        {
            let ev_object = ev["object_id"]
                .as_str()
                .ok_or(Error::new("invalid_evidence"))?;
            knowledge::check_read_access_in_tx(&mut tx, ctx, ev_object).await?;
        }
        v
    } else {
        super::knowledge::check_refs_in_tx(&mut tx, ctx, &input["evidence"]).await?;
        let v = knowledge::propose_in_tx(&mut tx, ctx, &id(), &input).await?;
        knowledge::corrections::record_in_tx(&mut tx, ctx, &command, &v).await?;
        v
    };
    tx.commit().await?;
    Ok(v)
}
async fn visible_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    v: &Value,
    lock_authorization: bool,
) -> Result<bool> {
    let object = v["object_id"].as_str().ok_or(Error::new("invalid_input"))?;
    let current = knowledge::read_in_tx(tx, ctx, object, None, true).await?;
    let maintenance = if lock_authorization {
        access::maintenance_in_tx(tx, ctx, object).await?
    } else {
        access::maintenance_snapshot_in_tx(tx, ctx, object).await?
    };
    let can_review = maintenance["can_edit"] == true;
    // 纠错含系统复制的 original_value；停用文档仅对有维护权的负责人与超级维护者可见。
    if current["kind"] == "document" && current["state"] == "disabled" && !can_review {
        return Err(Error::new("not_available"));
    }
    if v["submitter_id"] != ctx.user_id && !can_review {
        return Err(Error::new("not_available"));
    }
    Ok(can_review)
}
async fn view_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    mut v: Value,
    lock_authorization: bool,
) -> Result<Value> {
    let can_review = visible_in_tx(tx, ctx, &v, lock_authorization).await?;
    v["can_review"] = json!(can_review && v["state"] != "applied");
    v["can_revise"] = json!(v["submitter_id"] == ctx.user_id && v["state"] != "applied");
    Ok(v)
}
pub async fn read(pool: &MySqlPool, ctx: &AccessContext, correction: &str) -> Result<Value> {
    let mut tx = AppTx::begin(pool).await?;
    let v = knowledge::corrections::read_in_tx(&mut tx, ctx, correction, false).await?;
    let v = view_in_tx(&mut tx, ctx, v, false).await?;
    tx.commit().await?;
    Ok(v)
}
pub async fn list(pool: &MySqlPool, ctx: &AccessContext, after: Option<&str>) -> Result<Value> {
    let mut tx = AppTx::begin(pool).await?;
    let ids = access::maintainable_ids_in_tx(&mut tx, ctx).await?;
    let mut rows = knowledge::corrections::page_in_tx(
        &mut tx,
        ctx,
        access::is_super_maintainer(ctx)?,
        &ids,
        after,
    )
    .await?;
    let next = if rows.len() > 50 {
        rows.truncate(50);
        rows.last().map(|v| v["id"].clone())
    } else {
        None
    };
    let mut values = Vec::new();
    for row in rows {
        match view_in_tx(&mut tx, ctx, row, false).await {
            Ok(v) => values.push(v),
            Err(e) if e.code == "not_available" => {}
            Err(e) => return Err(e),
        }
    }
    tx.commit().await?;
    Ok(json!({"corrections":values,"next_after_id":next}))
}
async fn check_content_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    input: &Value,
) -> Result<String> {
    let object = input["object_id"]
        .as_str()
        .ok_or(Error::new("invalid_input"))?;
    // 同序锁定目标和依据，防止核验与保存之间被改版或停用。
    let mut refs = vec![(
        object.to_owned(),
        epoch(input["base_version"].as_str().unwrap_or(""))?,
    )];
    for r in input["evidence"]
        .as_array()
        .ok_or(Error::new("invalid_input"))?
    {
        refs.push((
            r["object_id"].as_str().unwrap_or("").to_owned(),
            epoch(r["version"].as_str().unwrap_or(""))?,
        ));
    }
    knowledge::lock_versions_in_tx(tx, ctx, &refs).await?;
    super::knowledge::check_refs_in_tx(tx, ctx, &input["evidence"]).await?;
    let object = knowledge::read_in_tx(tx, ctx, object, None, false).await?;
    super::knowledge::assert_source_in_tx(tx, ctx, &object).await?;
    let entry = object["entries"]
        .as_array()
        .and_then(|entries| entries.iter().find(|e| e["entry_id"] == input["entry_id"]))
        .ok_or(Error::new("invalid_evidence"))?;
    Ok(entry["effective_value"].as_str().unwrap_or("").to_owned())
}
fn copy_content(v: &mut Value, input: &Value) {
    for k in [
        "object_id",
        "base_version",
        "entry_id",
        "value",
        "reason",
        "evidence",
    ] {
        v[k] = input[k].clone();
    }
}

pub async fn change(
    pool: &MySqlPool,
    ctx: &AccessContext,
    correction: Option<&str>,
    action: &str,
    input: Value,
) -> Result<Value> {
    let mut tx = AppTx::begin(pool).await?;
    let initial = if let Some(correction) = correction {
        Some(knowledge::corrections::read_in_tx(&mut tx, ctx, correction, false).await?)
    } else {
        None
    };
    // 当前授权先于幂等回执检查；撤权者不能用旧操作读取正式保存内容。
    if let Some(v) = &initial {
        let reviewer = visible_in_tx(&mut tx, ctx, v, true).await?;
        if action == "revise" {
            if v["submitter_id"] != ctx.user_id {
                return Err(Error::new("forbidden"));
            }
        } else if !reviewer {
            return Err(Error::new("forbidden"));
        }
    } else {
        let target = input["object_id"].as_str().unwrap_or("");
        knowledge::read_in_tx(&mut tx, ctx, target, None, false).await?;
        // 提出者只需可读；提前锁定授权快照，保持 ownership → knowledge 的顺序。
        access::maintenance_in_tx(&mut tx, ctx, target).await?;
    }
    if input
        .get("reason")
        .is_some_and(|v| v.as_str().is_none_or(|s| s.trim().is_empty()))
    {
        return Err(Error::new("invalid_input"));
    }
    let command = json!({"action":action,"id":correction,"input":input});
    if let Some(v) = knowledge::corrections::begin_in_tx(&mut tx, ctx, &command).await? {
        let v = view_in_tx(&mut tx, ctx, v, true).await?;
        tx.commit().await?;
        return Ok(v);
    }
    let original = if action == "submit" || action == "revise" {
        Some(check_content_in_tx(&mut tx, ctx, &input).await?)
    } else if action == "apply" {
        let v = initial.as_ref().ok_or(Error::new("invalid_input"))?;
        if input["expected_version"] != v["base_version"] {
            return Err(Error::new("version_conflict"));
        }
        Some(check_content_in_tx(&mut tx, ctx, v).await?)
    } else {
        None
    };
    let mut v = if let Some(correction) = correction {
        let v = knowledge::corrections::read_in_tx(&mut tx, ctx, correction, true).await?;
        if v["revision"] != input["expected_revision"] || v["state"] == "applied" {
            return Err(Error::new("version_conflict"));
        }
        v
    } else {
        json!({"id":id(),"submitter_id":ctx.user_id,"revision":"0","state":"submitted","reviewer_id":null,"review_reason":null,"applied_by":null,"applied_version":null,"applied_value":null})
    };
    match action {
        "submit" | "revise" => {
            if action == "revise"
                && (v["object_id"] != input["object_id"] || v["entry_id"] != input["entry_id"])
            {
                return Err(Error::new("invalid_input"));
            }
            copy_content(&mut v, &input);
            v["original_value"] = json!(original);
            v["state"] = json!("submitted");
            v["reviewer_id"] = Value::Null;
            v["review_reason"] = Value::Null;
        }
        "review" => {
            if v["state"] != "submitted" {
                return Err(Error::new("version_conflict"));
            }
            v["state"] = input["decision"].clone();
            v["reviewer_id"] = json!(ctx.user_id);
            v["review_reason"] = input["reason"].clone();
        }
        "apply" => {
            if v["state"] != "accepted" {
                return Err(Error::new("version_conflict"));
            }
            let edit = json!({"operation_id":input["operation_id"],"expected_version":input["expected_version"],"entry_id":v["entry_id"],"value":input["value"]});
            let saved = knowledge::save_edit_in_tx(
                &mut tx,
                ctx,
                v["object_id"].as_str().unwrap_or(""),
                &edit,
                None,
            )
            .await?;
            super::dependency_registration::after_content_saved_in_tx(
                &mut tx,
                ctx,
                std::slice::from_ref(&saved),
            )
            .await?;
            v["state"] = json!("applied");
            v["applied_version"] = saved["version"].clone();
            v["applied_value"] = input["value"].clone();
            v["applied_by"] = json!(ctx.user_id);
        }
        _ => return Err(Error::new("invalid_input")),
    }
    v["revision"] = json!((epoch(v["revision"].as_str().unwrap_or(""))? + 1).to_string());
    knowledge::corrections::save_in_tx(&mut tx, ctx, &v).await?;
    knowledge::corrections::record_in_tx(&mut tx, ctx, &command, &v).await?;
    let v = view_in_tx(&mut tx, ctx, v, true).await?;
    tx.notify(crate::live_changes::Change::Corrections {
        space_id: ctx.space_id.clone(),
    });
    tx.commit().await?;
    Ok(v)
}

pub async fn register_catalog_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    catalog: &Value,
) -> Result<()> {
    let mut objects = catalog["objects"]
        .as_array()
        .ok_or(Error::new("invalid_input"))?
        .iter()
        .collect::<Vec<_>>();
    objects.sort_by_key(|o| o["id"].as_str().unwrap_or(""));
    for object in &objects {
        let id = object["id"].as_str().ok_or(Error::new("invalid_input"))?;
        let parent = if object["kind"] == "field" {
            object["related_ids"]
                .as_array()
                .into_iter()
                .flatten()
                .find_map(|r| {
                    objects
                        .iter()
                        .find(|o| o["kind"] == "table" && o["id"] == *r)
                        .and_then(|o| o["id"].as_str())
                })
        } else {
            None
        };
        access::register_in_tx(
            tx,
            ctx,
            id,
            parent.unwrap_or(id),
            if object["kind"] == "table" || object["kind"] == "field" {
                "datasight"
            } else {
                "system"
            },
        )
        .await?;
    }
    Ok(())
}
