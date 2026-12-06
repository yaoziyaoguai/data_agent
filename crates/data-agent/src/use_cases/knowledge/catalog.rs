use super::*;

fn catalog_ownership_rows(catalog: &Value) -> Result<Vec<(String, String, &'static str)>> {
    let mut objects = catalog["objects"]
        .as_array()
        .ok_or(Error::new("invalid_input"))?
        .iter()
        .collect::<Vec<_>>();
    objects.sort_by_key(|o| o["id"].as_str().unwrap_or(""));
    let tables: std::collections::HashSet<&str> = objects
        .iter()
        .filter(|o| o["kind"] == "table")
        .filter_map(|o| o["id"].as_str())
        .collect();
    let mut rows = Vec::with_capacity(objects.len());
    for object in objects {
        let id = object["id"].as_str().ok_or(Error::new("invalid_input"))?;
        let parent = if object["kind"] == "field" {
            object["related_ids"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .find(|related| tables.contains(related))
        } else {
            None
        };
        let source = if object["kind"] == "table" || object["kind"] == "field" {
            "datasight"
        } else {
            "system"
        };
        rows.push((id.to_owned(), parent.unwrap_or(id).to_owned(), source));
    }
    Ok(rows)
}

async fn after_seeded_fanout_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    saved: &[Value],
) -> Result<()> {
    let targets: Vec<(&str, &str)> = saved
        .iter()
        .map(|object| {
            (
                object["kind"].as_str().unwrap_or(""),
                object["id"].as_str().unwrap_or(""),
            )
        })
        .collect();
    let with_dependents =
        knowledge::dependency_index::dependents_exist_batch_in_tx(tx, ctx, &targets).await?;
    for object in saved {
        let kind = object["kind"].as_str().unwrap_or("");
        let id = object["id"].as_str().unwrap_or("");
        let target_kind = if kind == "document" {
            "document"
        } else {
            "knowledge"
        };
        if with_dependents.contains(&(target_kind.to_owned(), id.to_owned())) {
            let fanout_resource = match kind {
                "document" => format!("document-{id}"),
                _ => id.to_owned(),
            };
            jobs::enqueue_source_in_tx(
                tx,
                "source_fanout",
                &fanout_resource,
                epoch(object["version"].as_str().unwrap_or("0"))?,
            )
            .await?;
        }
    }
    tx.notify(crate::live_changes::Change::Catalog {
        space_id: ctx.space_id.clone(),
    });
    Ok(())
}

// 批量保存后的跨模块登记：与 after_content_saved_in_tx 语义完全等价，
// 合并收集全部依赖行与平台正文，避免 547 表导入时逐对象往返查库与重复哈希。
pub(in crate::use_cases) async fn after_seeded_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    saved: &[Value],
) -> Result<()> {
    if saved.is_empty() {
        return Ok(());
    }
    let mut all_rows = Vec::new();
    let mut platform_pairs = Vec::new();
    let mut seen_platform = std::collections::HashSet::new();
    for object in saved {
        let indexed = knowledge::dependency_index::rows_for_object(object)?;
        for row in &indexed.rows {
            if row.target_kind == "platform"
                && seen_platform.insert((row.target_id.clone(), row.target_revision))
            {
                platform_pairs.push((row.target_id.clone(), row.target_revision));
            }
        }
        all_rows.extend(indexed.rows);
    }
    let platform_bodies = ingestion::snapshot_bodies_in_tx(tx, &platform_pairs).await?;
    knowledge::dependency_index::write_target_fingerprints_in_tx(tx, &all_rows, &platform_bodies)
        .await?;
    after_seeded_fanout_in_tx(tx, ctx, saved).await
}

pub(crate) async fn sync_catalog(pool: &MySqlPool, ctx: &AccessContext) -> Result<()> {
    // 空授权登记不授予维护权；单独提交，避免提前固定随后来源同步的旧快照。
    let ownership_rows = catalog_ownership_rows(&ingestion::synthetic_catalog()?)?;
    let mut registration = AppTx::begin(pool).await?;
    access::register_batch_in_tx(&mut registration, ctx, &ownership_rows).await?;
    registration.commit().await?;
    let mut transaction = AppTx::begin(pool).await?;
    let tx = &mut transaction;
    let changes = ingestion::sync_sources_in_tx(tx, ctx).await?;
    let changed = &changes.changed;
    let mut changed_catalog_objects = std::collections::HashSet::new();
    if changed
        .iter()
        .any(|(source, _)| source == "semantic-catalog")
    {
        let previous: Option<Value> = changes
            .previous_catalog
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map_err(|_| Error::new("invalid_input"))?;
        let current: Value =
            serde_json::from_str(&changes.catalog).map_err(|_| Error::new("invalid_input"))?;
        let previous_objects: std::collections::HashMap<_, _> = previous
            .as_ref()
            .and_then(|catalog| catalog["objects"].as_array())
            .into_iter()
            .flatten()
            .filter_map(|object| object["id"].as_str().map(|id| (id, object)))
            .collect();
        for object in current["objects"]
            .as_array()
            .ok_or(Error::new("invalid_input"))?
        {
            let id = object["id"].as_str().ok_or(Error::new("invalid_input"))?;
            if previous_objects.get(id).copied() != Some(object) {
                changed_catalog_objects.insert(id.to_owned());
            }
        }
    }
    let (catalog, platform_bodies) = current_catalog_with_bodies_in_tx(tx, ctx).await?;
    let objects = knowledge::list_in_tx(tx, ctx, false).await?;
    let (seeded, missing_fp_rows) =
        knowledge::seed_with_platform_bodies_in_tx(tx, ctx, &catalog, &platform_bodies).await?;
    if !seeded.is_empty() {
        if !missing_fp_rows.is_empty() {
            let mut missing_pairs = Vec::new();
            let mut seen = std::collections::HashSet::new();
            for row in &missing_fp_rows {
                if seen.insert((row.target_id.clone(), row.target_revision)) {
                    missing_pairs.push((row.target_id.clone(), row.target_revision));
                }
            }
            let extra_bodies = ingestion::snapshot_bodies_in_tx(tx, &missing_pairs).await?;
            knowledge::dependency_index::write_target_fingerprints_in_tx(
                tx,
                &missing_fp_rows,
                &extra_bodies,
            )
            .await?;
        }
        after_seeded_fanout_in_tx(tx, ctx, &seeded).await?;
    }
    for object in &objects {
        if (changed_catalog_objects.contains(object["id"].as_str().unwrap_or(""))
            || changed.iter().any(|(source, _)| {
                source != "semantic-catalog" && depends_on_source(object, source)
            }))
            && let Some(candidate) = catalog["objects"]
                .as_array()
                .and_then(|a| a.iter().find(|c| c["id"] == object["id"]))
        {
            let latest =
                knowledge::read_in_tx(tx, ctx, object["id"].as_str().unwrap_or(""), None, true)
                    .await?;
            let root_version = epoch(candidate["source_version"].as_str().unwrap_or("0"))?;
            let operation = crate::types::fingerprint(&json!(["sync", object["id"], changed]));
            let updated = knowledge::reanalyze_in_tx(
                tx,
                ctx,
                object["id"].as_str().unwrap_or(""),
                &json!({"operation_id":operation,"expected_version":latest["version"]}),
                root_version,
                candidate,
            )
            .await?;
            crate::use_cases::dependency_registration::after_content_saved_in_tx(
                tx,
                ctx,
                std::slice::from_ref(&updated),
            )
            .await?;
            let sources = sources_in_tx(tx, ctx).await?;
            crate::use_cases::prefill_materials::queue_in_tx(tx, ctx, &updated, sources).await?;
        }
    }
    transaction.commit().await
}
async fn sources_for_catalog_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    catalog: &Value,
) -> Result<(Vec<Value>, std::collections::HashMap<(String, u64), String>)> {
    let mut ids = std::collections::BTreeSet::from(["schema", "etl", "business-guide"]);
    for source in catalog["source_bundle"].as_array().into_iter().flatten() {
        ids.insert(source["id"].as_str().ok_or(Error::new("invalid_input"))?);
    }
    let id_list: Vec<String> = ids.iter().map(|name| (*name).to_owned()).collect();
    let versions = ingestion::source_versions_in_tx(tx, &ctx.space_id, &id_list).await?;
    let mut pairs = Vec::with_capacity(id_list.len());
    for name in &id_list {
        let version = *versions.get(name).ok_or(Error::new("not_available"))?;
        pairs.push((name.clone(), version));
    }
    let bodies = ingestion::snapshot_bodies_in_tx(tx, &pairs).await?;
    let mut sources = Vec::with_capacity(pairs.len());
    for (name, version) in pairs {
        let body = bodies
            .get(&(name.clone(), version))
            .ok_or(Error::new("not_available"))?;
        let version_text = version.to_string();
        sources.push(json!({
            "source_id": name,
            "version": version_text,
            "current_version": version_text,
            "body": body,
            "complete": true,
        }));
    }
    Ok((sources, bodies))
}

pub(super) async fn sources_in_tx(tx: &mut AppTx<'_>, ctx: &AccessContext) -> Result<Vec<Value>> {
    let version = ingestion::source_version_in_tx(tx, &ctx.space_id, "semantic-catalog").await?;
    let snapshot = ingestion::read_source_in_tx(tx, ctx, "semantic-catalog", version).await?;
    let catalog: Value = serde_json::from_str(snapshot["body"].as_str().unwrap_or(""))
        .map_err(|_| Error::new("invalid_input"))?;
    Ok(sources_for_catalog_in_tx(tx, ctx, &catalog).await?.0)
}

pub(super) async fn current_catalog_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
) -> Result<Value> {
    Ok(current_catalog_with_bodies_in_tx(tx, ctx).await?.0)
}

async fn current_catalog_with_bodies_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
) -> Result<(Value, std::collections::HashMap<(String, u64), String>)> {
    // 使用本次已落库的目录快照，避免同步中再次读取磁盘换成另一版候选。
    let catalog_version =
        ingestion::source_version_in_tx(tx, &ctx.space_id, "semantic-catalog").await?;
    let snapshot =
        ingestion::read_source_in_tx(tx, ctx, "semantic-catalog", catalog_version).await?;
    let mut catalog: Value = serde_json::from_str(snapshot["body"].as_str().unwrap_or(""))
        .map_err(|_| Error::new("invalid_input"))?;
    if catalog["synthetic"] != true {
        return Err(Error::new("invalid_input"));
    }
    // 复用已解析的 catalog 快照批量读取来源正文，避免重复读库与二次解析 1.5MB 目录 JSON。
    let (sources, bodies) = sources_for_catalog_in_tx(tx, ctx, &catalog).await?;
    let source_versions: std::collections::HashMap<&str, &Value> = sources
        .iter()
        .filter_map(|source| {
            source["source_id"]
                .as_str()
                .map(|id| (id, &source["version"]))
        })
        .collect();
    // 沿同一已落库快照建立别名集合；逐文档重读磁盘会混版并重复解析整份目录。
    let table_aliases = catalog["objects"]
        .as_array()
        .ok_or(Error::new("invalid_input"))?
        .iter()
        .filter(|object| object["kind"] == "table")
        .filter_map(|object| object["id"].as_str().map(str::to_owned))
        .collect();
    for object in catalog["objects"]
        .as_array_mut()
        .ok_or(Error::new("invalid_input"))?
    {
        if let Some(version) = object["source_id"]
            .as_str()
            .and_then(|source_id| source_versions.get(source_id))
        {
            object["source_version"] = (*version).clone();
        }
        ingestion::prefill::refresh_facts(object, &sources)?;
        ingestion::catalog::link_synthetic_documents(&ctx.space_id, object, &table_aliases);
    }
    Ok((catalog, bodies))
}

pub(in crate::use_cases) async fn semantic_object_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    object: Value,
) -> Result<Value> {
    let mut tx_cache = SemanticTxCache::default();
    semantic_object_cached_in_tx(tx, ctx, object, &mut tx_cache).await
}

pub(super) async fn semantic_object_cached_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    mut object: Value,
    tx_cache: &mut SemanticTxCache,
) -> Result<Value> {
    if object["kind"] != "query_example"
        && !object["entries"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|entry| !entry["effective_structure"].is_null())
    {
        return Ok(object);
    }
    let dependencies = match current_structure_refs_cached_in_tx(tx, ctx, &object, tx_cache).await {
        Ok(mut references) => {
            references.extend(knowledge::semantic_dependencies(&object));
            Some(references)
        }
        Err(error)
            if matches!(
                error.code,
                "stale_knowledge" | "not_available" | "invalid_input" | "unsupported"
            ) =>
        {
            None
        }
        Err(error) => return Err(error),
    };
    let checked = if let Some(dependencies) = dependencies {
        if object["kind"] == "query_example" && dependencies.is_empty() {
            None
        } else {
            match checked_refs_cached_in_tx(tx, ctx, &json!(dependencies), tx_cache).await {
                Ok(references) => Some(references),
                Err(error) if matches!(error.code, "stale_knowledge" | "not_available") => None,
                Err(error) => return Err(error),
            }
        }
    } else {
        None
    };
    if let Some(references) = checked {
        object["structure_dependencies"] = json!(references);
        object["structure_coverage"] = json!({"state":"complete","notes":[]});
    } else {
        for entry in object["entries"].as_array_mut().into_iter().flatten() {
            if !entry["effective_structure"].is_null() {
                entry["effective_structure"] = Value::Null;
                entry["structure_gap"] =
                    json!("计算规则的依赖已变化或不可用，须由负责人重新核对。");
            }
        }
        object["structure_dependencies"] = json!([]);
        object["structure_coverage"] = json!({"state":"missing_semantics","notes":["计算规则的依赖不完整或已变化，当前结构不能采用。"]});
    }
    Ok(object)
}
