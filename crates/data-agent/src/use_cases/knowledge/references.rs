use super::*;

pub async fn check_refs_in_tx(tx: &mut AppTx<'_>, ctx: &AccessContext, refs: &Value) -> Result<()> {
    checked_refs_in_tx(tx, ctx, refs, None, false)
        .await
        .map(|_| ())
}

// 上下文权威核的是已交付引用：结构列已不在当前DDL、表DDL已改版或旧绑定补不了证的条目
// 由读取按缺口交付，不因此拒绝整份正文；停用、撤权等失效仍拒绝，采用路径继续走
// check_refs_in_tx。
pub async fn check_delivered_refs_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    refs: &Value,
) -> Result<()> {
    checked_refs_in_tx(tx, ctx, refs, None, true)
        .await
        .map(|_| ())
}

// 写入时无法采用的引用是冲突；资料读取仍用 not_available 表示内容不可交付。
pub(in crate::use_cases) async fn check_adoptable_refs_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    refs: &Value,
) -> Result<()> {
    check_refs_in_tx(tx, ctx, refs).await.map_err(|error| {
        if error.code == "not_available" {
            Error::new("stale_knowledge")
        } else {
            error
        }
    })
}

pub(in crate::use_cases) async fn check_refs_for_task_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    refs: &Value,
    gate: Option<&crate::use_cases::source_limits::SourceGate>,
) -> Result<()> {
    checked_refs_in_tx(tx, ctx, refs, gate, false)
        .await
        .map(|_| ())
}

// 单只读事务内共享的语义绑定与引用核验缓存，随事务提交即丢弃，不跨请求保存状态。
#[derive(Default)]
pub(super) struct SemanticTxCache {
    pub(super) bindings: knowledge::TableBindingTxCache,
    checked_refs: std::collections::HashMap<String, std::result::Result<Vec<Value>, &'static str>>,
    structure_refs: std::collections::HashMap<(String, u64), Value>,
}

impl SemanticTxCache {
    // 对已预取的底层表 DDL 引用做一次批量结构核验与依赖游走，消除多表字段命中时的 N 次逐表往返。
    pub(super) async fn prefetch_checked_table_ddls_in_tx(
        &mut self,
        tx: &mut AppTx<'_>,
        ctx: &AccessContext,
    ) -> Result<()> {
        let mut requests = Vec::new();
        let mut cache_keys = Vec::new();
        for (table_id, version) in self.bindings.cached_table_versions() {
            let ref_list =
                json!([{"object_id": table_id, "version": version.to_string(), "path": "ddl"}]);
            let key = crate::types::fingerprint(&ref_list);
            if self.checked_refs.contains_key(&key) {
                continue;
            }
            requests.push((table_id, version, "ddl".to_owned()));
            cache_keys.push(key);
        }
        if requests.is_empty() {
            return Ok(());
        }
        let fetched = knowledge::read_selected_structures_batch_in_tx(tx, ctx, &requests).await?;
        let mut valid_items = Vec::new();
        let mut selections = Vec::new();
        for ((key, (table_id, version, _)), item) in
            cache_keys.into_iter().zip(requests).zip(fetched)
        {
            match item {
                Ok(v) => {
                    let Some(entry_path) = v["entries"]
                        .as_array()
                        .filter(|entries| entries.len() == 1)
                        .and_then(|entries| entries[0]["path"].as_str())
                        .map(str::to_owned)
                    else {
                        continue;
                    };
                    if v["mapping_state"] != "complete"
                        || !v["entries"][0]["effective_structure"].is_null()
                        || !knowledge::semantic_dependencies(&v).is_empty()
                    {
                        continue;
                    }
                    selections.push(knowledge::dependency_index::DependencySelection {
                        object_id: table_id.clone(),
                        version,
                        path: entry_path.clone(),
                    });
                    valid_items.push((
                        key,
                        json!({"object_id": table_id, "version": version.to_string(), "path": entry_path}),
                    ));
                }
                Err(code) if matches!(code, "stale_knowledge" | "not_available") => {
                    self.checked_refs.insert(key, Err(code));
                }
                Err(_) => {}
            }
        }
        if selections.is_empty() {
            return Ok(());
        }
        // walk_selected_required_batch_in_tx 单批上限 200；按 200 分片预取，避免候选跨引超 200 张表触发 payload_limit。
        for (selection_chunk, item_chunk) in selections.chunks(200).zip(valid_items.chunks(200)) {
            let verdict =
                walk_selected_required_batch_in_tx(tx, &ctx.space_id, selection_chunk).await?;
            if verdict.stale.is_empty() {
                for (key, reference) in item_chunk {
                    self.checked_refs
                        .insert(key.clone(), Ok(vec![reference.clone()]));
                }
            }
        }
        Ok(())
    }
}

// 批量层序依赖游走：与 dependency_validation::walk_selected_required_in_tx 语义完全等价，
// 每层先去重再批量 resolve_selections_exact_in_tx，消除多字段指向同表时的数十次逐条往返。
pub(in crate::use_cases) async fn walk_required_batch_in_tx(
    tx: &mut AppTx<'_>,
    space: &str,
    roots: &[(String, u64)],
) -> Result<crate::use_cases::dependency_validation::DependencyVerdict> {
    let selections: Vec<_> = roots
        .iter()
        .cloned()
        .map(knowledge::dependency_index::DependencySelection::from)
        .collect();
    walk_selected_required_batch_in_tx(tx, space, &selections).await
}

pub(in crate::use_cases) async fn walk_selected_required_batch_in_tx(
    tx: &mut AppTx<'_>,
    space: &str,
    roots: &[knowledge::dependency_index::DependencySelection],
) -> Result<crate::use_cases::dependency_validation::DependencyVerdict> {
    use crate::use_cases::dependency_validation::{DependencyVerdict, StaleDependency};
    use knowledge::dependency_index::{
        DependencyRow, DependencySelection, complete_selections_in_tx, content_fingerprint,
        resolve_selections_exact_in_tx, selected_dependencies_in_tx,
    };
    use std::collections::{HashMap, HashSet};

    if roots.len() > 200 {
        return Err(Error::new("payload_limit"));
    }
    let mut verdict = DependencyVerdict::default();
    let mut visited: HashSet<DependencySelection> = roots.iter().cloned().collect();
    let mut bodies: HashMap<(String, String), Option<Value>> = HashMap::new();
    let mut frontier = roots.to_vec();
    while !frontier.is_empty() {
        let mut mapped = Vec::new();
        for chunk in frontier.chunks(200) {
            let known = complete_selections_in_tx(tx, chunk).await?;
            for owner in chunk {
                if known.contains(owner) {
                    mapped.push(owner.clone());
                } else {
                    verdict
                        .unknown
                        .push((owner.object_id.clone(), owner.version));
                }
            }
        }
        let mut rows: Vec<DependencyRow> = Vec::new();
        for chunk in mapped.chunks(200) {
            rows.extend(selected_dependencies_in_tx(tx, chunk, Some("required")).await?);
        }
        let mut platform_ids = Vec::new();
        let mut object_ids = Vec::new();
        for row in &rows {
            match row.target_kind.as_str() {
                "platform" => platform_ids.push(row.target_id.clone()),
                _ => object_ids.push(row.target_id.clone()),
            }
        }
        platform_ids.sort();
        platform_ids.dedup();
        object_ids.sort();
        object_ids.dedup();
        let mut current: HashMap<(String, String), Option<u64>> = HashMap::new();
        for (id, version) in ingestion::source_versions_in_tx(tx, space, &platform_ids).await? {
            current.insert(("platform".to_owned(), id), Some(version));
        }
        for (id, version) in knowledge::enabled_versions_in_tx(tx, &object_ids).await? {
            current.insert(("object".to_owned(), id), Some(version));
        }
        let mut to_resolve: Vec<DependencySelection> = Vec::new();
        let mut to_resolve_seen: HashSet<DependencySelection> = HashSet::new();
        let mut raw_next: Vec<DependencySelection> = Vec::new();
        for row in rows {
            if row.target_id == row.owner_id && row.target_kind == "document" {
                continue;
            }
            let kind = if row.target_kind == "platform" {
                "platform"
            } else {
                "object"
            };
            let live = current
                .get(&(kind.to_owned(), row.target_id.clone()))
                .cloned()
                .flatten();
            let mut valid = live == Some(row.target_revision);
            if !valid && !row.target_fingerprint.is_empty() {
                let cache_key = (kind.to_owned(), row.target_id.clone());
                let body = if let Some(cached) = bodies.get(&cache_key) {
                    cached.clone()
                } else {
                    let loaded = if kind == "platform" {
                        ingestion::current_source_body_in_tx(tx, space, &row.target_id)
                            .await?
                            .map(Value::String)
                    } else {
                        knowledge::enabled_body_in_tx(tx, &row.target_id).await?
                    };
                    bodies.insert(cache_key, loaded.clone());
                    loaded
                };
                if let Some(body) = body {
                    valid = content_fingerprint(&row.target_kind, &body, &row.target_path)
                        == row.target_fingerprint;
                }
            }
            if !valid {
                verdict.stale.push(StaleDependency {
                    owner_id: row.owner_id,
                    entry_path: row.entry_path,
                    target_kind: row.target_kind,
                    target_id: row.target_id,
                    registered_revision: row.target_revision,
                    current_revision: live,
                });
            } else if row.target_kind == "knowledge" {
                let selected = DependencySelection {
                    object_id: row.target_id,
                    version: row.target_revision,
                    path: row.target_path,
                };
                if to_resolve_seen.insert(selected.clone()) {
                    to_resolve.push(selected.clone());
                }
                raw_next.push(selected);
            }
        }
        let mut next = Vec::new();
        if !to_resolve.is_empty() {
            let resolved_list = resolve_selections_exact_in_tx(tx, &to_resolve).await?;
            let resolved_map: HashMap<DependencySelection, Option<DependencySelection>> =
                to_resolve.into_iter().zip(resolved_list).collect();
            for selected in raw_next {
                match resolved_map.get(&selected).and_then(Option::as_ref) {
                    Some(target) => {
                        if visited.insert(target.clone()) {
                            next.push(target.clone());
                        }
                    }
                    None => verdict.unknown.push((selected.object_id, selected.version)),
                }
            }
        }
        frontier = next;
    }
    Ok(verdict)
}

pub(super) async fn current_structure_refs_cached_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    object: &Value,
    tx_cache: &mut SemanticTxCache,
) -> Result<Vec<Value>> {
    let object = if object["kind"] == "metric"
        && object["entries"]
            .as_array()
            .is_some_and(|entries| entries.len() == 1 && entries[0]["path"] == "sql")
    {
        let id = object["id"]
            .as_str()
            .ok_or(Error::new("invalid_evidence"))?;
        let version = epoch(object["version"].as_str().unwrap_or(""))?;
        let key = (id.to_owned(), version);
        let value = if let Some(cached) = tx_cache.structure_refs.get(&key) {
            cached.clone()
        } else {
            let loaded = knowledge::read_structure_refs_in_tx(tx, ctx, id, version).await?;
            tx_cache.structure_refs.insert(key, loaded.clone());
            loaded
        };
        std::borrow::Cow::Owned(value)
    } else {
        std::borrow::Cow::Borrowed(object)
    };
    let mut bindings =
        knowledge::read_current_bindings_cached_in_tx(tx, ctx, &object, &mut tx_cache.bindings)
            .await
            .map_err(|error| match error.code {
                "not_available" => Error::new("stale_knowledge"),
                _ => error,
            })?;
    for binding in &mut bindings {
        if !binding.fingerprint.is_empty() {
            continue;
        }
        let fact = binding
            .original_source
            .as_ref()
            .ok_or(Error::new("stale_knowledge"))?;
        let source = crate::use_cases::knowledge_sources::read_in_tx(
            tx,
            ctx,
            fact["source_id"]
                .as_str()
                .ok_or(Error::new("stale_knowledge"))?,
            Some(epoch(fact["version"].as_str().unwrap_or(""))?),
        )
        .await?;
        knowledge::prove_original_binding(binding, &source)?;
    }
    knowledge::validate_current_bindings_cached_in_tx(
        tx,
        ctx,
        &object,
        &bindings,
        &tx_cache.bindings,
    )
    .await
}

pub(super) async fn checked_refs_cached_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    refs: &Value,
    tx_cache: &mut SemanticTxCache,
) -> Result<Vec<Value>> {
    let key = crate::types::fingerprint(refs);
    if let Some(cached) = tx_cache.checked_refs.get(&key) {
        return match cached {
            Ok(references) => Ok(references.clone()),
            Err(code) => Err(Error::new(code)),
        };
    }
    // 关系/案例可能包含多条已各自预核过的底表 DDL 引用，全部命中单条缓存时按原序去重合并。
    if let Some(items) = refs.as_array()
        && items.len() > 1
    {
        let mut all_hit = true;
        let mut merged = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for item in items {
            let item_key = crate::types::fingerprint(&json!([item]));
            match tx_cache.checked_refs.get(&item_key) {
                Some(Ok(sub_refs)) => {
                    for reference in sub_refs {
                        if seen.insert(crate::types::fingerprint(reference)) {
                            merged.push(reference.clone());
                        }
                    }
                }
                Some(Err(code)) => {
                    let code: &'static str = code;
                    tx_cache.checked_refs.insert(key, Err(code));
                    return Err(Error::new(code));
                }
                None => {
                    all_hit = false;
                    break;
                }
            }
        }
        if all_hit {
            tx_cache.checked_refs.insert(key, Ok(merged.clone()));
            return Ok(merged);
        }
    }
    match checked_refs_in_tx(tx, ctx, refs, None, false).await {
        Ok(references) => {
            tx_cache.checked_refs.insert(key, Ok(references.clone()));
            Ok(references)
        }
        Err(error) if matches!(error.code, "stale_knowledge" | "not_available") => {
            tx_cache.checked_refs.insert(key, Err(error.code));
            Err(error)
        }
        Err(error) => Err(error),
    }
}

// 依赖表读不到（停用、删除、撤权）只在这里返回stale_knowledge；绑定是否仍对当前
// DDL成立归下一段，读取已按缺口交付时不据此拒绝正文。
async fn table_bindings_in_tx<'a>(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    object: &'a Value,
) -> Result<(
    std::borrow::Cow<'a, Value>,
    Vec<knowledge::CurrentTableBinding>,
)> {
    // 指标的 SQL 和结构定义分别存放。只精读 SQL 时，仍需核同版定义绑定的底表。
    let object = if object["kind"] == "metric"
        && object["entries"]
            .as_array()
            .is_some_and(|entries| entries.len() == 1 && entries[0]["path"] == "sql")
    {
        std::borrow::Cow::Owned(
            knowledge::read_structure_refs_in_tx(
                tx,
                ctx,
                object["id"]
                    .as_str()
                    .ok_or(Error::new("invalid_evidence"))?,
                epoch(object["version"].as_str().unwrap_or(""))?,
            )
            .await?,
        )
    } else {
        std::borrow::Cow::Borrowed(object)
    };
    let bindings = knowledge::read_current_bindings_in_tx(tx, ctx, &object)
        .await
        .map_err(|error| match error.code {
            "not_available" => Error::new("stale_knowledge"),
            _ => error,
        })?;
    Ok((object, bindings))
}

// 依赖表已读齐；登记时的DDL或指纹对不上当前DDL，结构就不能采用。
async fn proven_structure_refs_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    object: &Value,
    mut bindings: Vec<knowledge::CurrentTableBinding>,
) -> Result<Vec<Value>> {
    for binding in &mut bindings {
        if !binding.fingerprint.is_empty() {
            continue;
        }
        let fact = binding
            .original_source
            .as_ref()
            .ok_or(Error::new("stale_knowledge"))?;
        let source = crate::use_cases::knowledge_sources::read_in_tx(
            tx,
            ctx,
            fact["source_id"]
                .as_str()
                .ok_or(Error::new("stale_knowledge"))?,
            Some(epoch(fact["version"].as_str().unwrap_or(""))?),
        )
        .await?;
        knowledge::prove_original_binding(binding, &source)?;
    }
    knowledge::validate_current_bindings_in_tx(tx, ctx, object, &bindings).await
}

// 历史分析核当前可访问身份与保存时来源关系，不需要旧资料全文。
// 普通修订不会撤销已保存分析；停用、删除或来源撤回仍拒绝。
pub async fn history_check_refs_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    refs: &Value,
) -> Result<()> {
    let items = refs.as_array().ok_or(Error::new("invalid_input"))?;
    if items.is_empty() {
        return Ok(());
    }
    let mut ids = Vec::new();
    let mut selections = Vec::new();
    let mut seen_selections = std::collections::HashSet::new();
    for reference in items {
        let id = reference["object_id"]
            .as_str()
            .ok_or(Error::new("invalid_input"))?;
        let version = crate::types::epoch(
            reference["version"]
                .as_str()
                .ok_or(Error::new("invalid_input"))?,
        )?;
        ids.push(id.to_owned());
        let selection = knowledge::dependency_index::DependencySelection {
            object_id: id.to_owned(),
            version,
            path: reference["path"].as_str().unwrap_or("").to_owned(),
        };
        if seen_selections.insert(selection.clone()) {
            selections.push(selection);
        }
    }
    knowledge::check_enabled_readable_ids_in_tx(tx, ctx, &ids).await?;
    let roots = knowledge::dependency_index::resolve_selections_in_tx(tx, &selections).await?;
    let mut document_ids = Vec::new();
    let mut platform_ids = Vec::new();
    let mut seen_sources = std::collections::HashSet::new();
    let mut unknown = Vec::new();
    for chunk in roots.chunks(200) {
        for root in
            knowledge::dependency_index::selected_contribution_roots_in_tx(tx, chunk).await?
        {
            if !root.unknown.is_empty() {
                unknown.extend(root.unknown);
            }
            for (kind, id) in root.sources {
                if !seen_sources.insert((kind.clone(), id.clone())) {
                    continue;
                }
                if kind == "document" {
                    document_ids.push(id);
                } else {
                    platform_ids.push(id);
                }
            }
        }
    }
    if !unknown.is_empty() && !legacy_history_available_in_tx(tx, ctx, &unknown).await? {
        // legacy回退（Fix N）：无索引行的存档按正文递归核验，与游走路径同
        // 口径——版本漂移容忍，撤下/删除/无头行拒绝。
        return Err(Error::new("not_available"));
    }
    if !document_ids.is_empty() {
        knowledge::check_enabled_in_space_in_tx(tx, &ctx.space_id, &document_ids).await?;
    }
    if !platform_ids.is_empty() {
        let existing =
            crate::modules::ingestion::source_versions_in_tx(tx, &ctx.space_id, &platform_ids)
                .await?;
        if platform_ids.iter().any(|id| !existing.contains_key(id)) {
            return Err(Error::new("not_available"));
        }
    }
    Ok(())
}

// legacy历史回退：无依赖索引行的存档成员按其登记修订的存档正文分治核验——
// 文档目标核当前enabled头存在，平台目标核source头行，知识目标核当前enabled
// 存在后将其登记修订入队继续核验。visited上限150防环与失控链；重访视为已核。
// 只核存在与启停（版本漂移容忍），撤下（停用/删除/无头行）拒绝。
async fn legacy_history_available_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    members: &[(String, u64)],
) -> Result<bool> {
    let mut visited = std::collections::HashSet::new();
    let mut queue = std::collections::VecDeque::from(members.to_vec());
    while let Some((object, version)) = queue.pop_front() {
        if visited.len() >= 150 {
            return Ok(false);
        }
        if !visited.insert((object.clone(), version)) {
            continue;
        }
        let Some(body) = knowledge::archived_body_in_tx(tx, ctx, &object, version).await? else {
            return Ok(false);
        };
        let indexed = knowledge::dependency_index::rows_for_object(&body)?;
        for row in indexed.rows.iter().filter(|row| row.effective) {
            match row.target_kind.as_str() {
                "knowledge" => {
                    if knowledge::enabled_head_in_tx(tx, &row.target_id)
                        .await?
                        .is_none_or(|(space, _)| space != ctx.space_id)
                    {
                        return Ok(false);
                    }
                    queue.push_back((row.target_id.clone(), row.target_revision));
                }
                "document" => {
                    if knowledge::enabled_head_in_tx(tx, &row.target_id)
                        .await?
                        .is_none_or(|(space, _)| space != ctx.space_id)
                    {
                        return Ok(false);
                    }
                }
                _ => {
                    if !crate::modules::ingestion::source_versions_in_tx(
                        tx,
                        &ctx.space_id,
                        std::slice::from_ref(&row.target_id),
                    )
                    .await?
                    .contains_key(&row.target_id)
                    {
                        return Ok(false);
                    }
                }
            }
        }
    }
    Ok(true)
}

// 只标出本次引用身份和失败用途，不在拒绝中返回受限正文或新的对象身份。
fn knowledge_reference_error(error: Error, reference: &Value, usage: &str) -> Error {
    if error.code != "stale_knowledge" {
        return error;
    }
    error.with_message(format!(
        "{usage}失效：{}@{}#{}。",
        reference["object_id"].as_str().unwrap_or(""),
        reference["version"].as_str().unwrap_or(""),
        reference["path"].as_str().unwrap_or("整对象")
    ))
}

// 交付案例时保留实际核验过的传递依赖，后续上下文只校验这些明确引用。
// structure_gap_delivered：调用方已把结构列不在当前DDL的条目按缺口交付。
pub(super) async fn checked_refs_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    refs: &Value,
    gate: Option<&crate::use_cases::source_limits::SourceGate>,
    structure_gap_delivered: bool,
) -> Result<Vec<Value>> {
    let mut pending = refs.as_array().ok_or(Error::new("invalid_input"))?.clone();
    let direct = pending.len();
    let mut checked = std::collections::HashSet::new();
    let mut references = Vec::new();
    let mut index = 0;
    while index < pending.len() {
        if pending.len() > 150 {
            return Err(Error::new("invalid_input"));
        }
        let mut r = pending[index].clone();
        index += 1;
        let v = knowledge::read_selected_structure_in_tx(
            tx,
            ctx,
            r["object_id"].as_str().unwrap_or(""),
            epoch(r["version"].as_str().unwrap_or(""))?,
            r["path"].as_str(),
        )
        .await
        .map_err(|error| knowledge_reference_error(error, &r, "知识正文版本"))?;
        let path = if r["path"].as_str().is_some_and(|p| !p.is_empty()) {
            let path = v["entries"][0]["path"]
                .as_str()
                .ok_or(Error::new("invalid_evidence"))?
                .to_owned();
            r["path"] = json!(path);
            path
        } else {
            String::new()
        };
        let key = crate::types::fingerprint(&r);
        if !checked.insert(key) {
            continue;
        }
        // 依赖表停用、撤权仍拒绝。读取已把不成立的绑定换成缺口，复核不因此拒绝整份正文。
        let gap = |error: &Error| {
            structure_gap_delivered
                && matches!(
                    error.code,
                    "stale_knowledge" | "invalid_input" | "unsupported"
                )
        };
        match table_bindings_in_tx(tx, ctx, &v).await {
            Ok((object, bindings)) => {
                match proven_structure_refs_in_tx(tx, ctx, &object, bindings).await {
                    Ok(dependencies) => pending.extend(dependencies),
                    Err(error) if gap(&error) => {}
                    Err(error) => return Err(knowledge_reference_error(error, &r, "结构绑定")),
                }
            }
            Err(error)
                if structure_gap_delivered
                    && matches!(error.code, "invalid_input" | "unsupported") => {}
            Err(error) => return Err(knowledge_reference_error(error, &r, "结构绑定")),
        }
        assert_selection_sources_in_tx(tx, ctx, &v, &path)
            .await
            .map_err(|error| knowledge_reference_error(error, &r, "所选条目必要依据"))?;
        if let Some(gate) = gate
            && index <= direct
            && !gate.allows_object(&v)?
        {
            return Err(Error::new("source_not_allowed"));
        }
        pending.extend(knowledge::semantic_dependencies(&v));
        references.push(r);
    }
    Ok(references)
}

pub(in crate::use_cases) async fn assert_selection_sources_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    selection: &Value,
    path: &str,
) -> Result<()> {
    if selection["mapping_state"] == "complete" {
        return crate::use_cases::knowledge_sources::assert_selected_in_tx(
            tx, ctx, selection, path,
        )
        .await;
    }
    // 旧卡还没有条目级映射。窄读补齐整卡必要来源，续页和重放复用同一判定。
    let id = selection["id"]
        .as_str()
        .ok_or(Error::new("invalid_evidence"))?;
    let card = knowledge::source_reference_objects_in_tx(tx, ctx, &[id.to_owned()])
        .await?
        .pop()
        .ok_or(Error::new("not_available"))?;
    crate::use_cases::knowledge_sources::assert_selected_in_tx(tx, ctx, &card, path).await
}

pub(super) async fn check_input_structure_sources_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    input: &Value,
) -> Result<()> {
    let object = json!({"entries":[{"effective_structure":input["structured_value"]}]});
    let dependencies = knowledge::structure_dependencies(&object);
    check_refs_in_tx(tx, ctx, &json!(dependencies)).await
}
pub async fn assert_source_in_tx(tx: &mut AppTx<'_>, ctx: &AccessContext, v: &Value) -> Result<()> {
    crate::use_cases::knowledge_sources::assert_in_tx(tx, ctx, v).await
}
