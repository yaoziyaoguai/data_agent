use super::*;
use crate::use_cases::dependency_validation::{DependencyVerdict, StaleDependency};
use knowledge::dependency_index::{
    DependencyRow, DependencySelection, complete_effective_dependencies_in_tx, content_fingerprint,
    resolve_selections_exact_in_tx,
};
use std::collections::{HashMap, HashSet};

// 单只读事务内共享的依赖游走缓存：随事务提交立即释放，绝不跨请求缓存版本或权限。
// 消除 ranked_candidates、层序依赖展开、表绑定读取与 DDL 引用核验之间的重复查库。
#[derive(Default)]
pub(super) struct WalkTxCache {
    checked_owners: HashSet<(String, u64)>,
    pub(super) complete: HashSet<(String, u64)>,
    pub(super) dep_rows: HashMap<(String, u64), Vec<DependencyRow>>,
    source_versions: HashMap<String, Option<u64>>,
    enabled_objects: HashMap<String, Option<u64>>,
    bodies: HashMap<(String, String), Option<Value>>,
    clean_selections: HashSet<(String, u64, String)>,
}

impl WalkTxCache {
    // 同事务 candidate_meta 已返回当前启停与版本；仅将明确 enabled 对象预填进缓存
    // （缺失元信息可能因目录权限过滤而非未启用，故仅缓存已知 enabled，不负缓存 None）。
    pub(super) fn seed_enabled_from_meta(&mut self, meta: &HashMap<String, Option<Value>>) {
        for (id, value) in meta {
            if let Some(obj) = value
                && obj["state"] == "enabled"
                && let Some(version) = obj["version"].as_str().and_then(|v| v.parse::<u64>().ok())
            {
                self.enabled_objects.insert(id.clone(), Some(version));
            }
        }
    }

    pub(super) async fn ensure_owners_in_tx(
        &mut self,
        tx: &mut AppTx<'_>,
        owners: &[(String, u64)],
    ) -> Result<()> {
        let mut missing = Vec::new();
        let mut seen = HashSet::new();
        for owner in owners {
            if !self.checked_owners.contains(owner) && seen.insert(owner.clone()) {
                missing.push(owner.clone());
            }
        }
        for chunk in missing.chunks(200) {
            let (complete, rows) =
                complete_effective_dependencies_in_tx(tx, chunk, Some("required")).await?;
            for owner in chunk {
                self.checked_owners.insert(owner.clone());
                if complete.contains(owner) {
                    self.complete.insert(owner.clone());
                    self.dep_rows.entry(owner.clone()).or_default();
                }
            }
            for row in rows {
                self.dep_rows
                    .entry((row.owner_id.clone(), row.owner_version))
                    .or_default()
                    .push(row);
            }
        }
        Ok(())
    }

    async fn ensure_source_versions_in_tx(
        &mut self,
        tx: &mut AppTx<'_>,
        space: &str,
        ids: &[String],
    ) -> Result<()> {
        let missing: Vec<String> = ids
            .iter()
            .filter(|id| !self.source_versions.contains_key(id.as_str()))
            .cloned()
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        let fetched = ingestion::source_versions_in_tx(tx, space, &missing).await?;
        for id in missing {
            let version = fetched.get(&id).copied();
            self.source_versions.insert(id, version);
        }
        Ok(())
    }

    async fn ensure_enabled_objects_in_tx(
        &mut self,
        tx: &mut AppTx<'_>,
        ids: &[String],
    ) -> Result<()> {
        let missing: Vec<String> = ids
            .iter()
            .filter(|id| !self.enabled_objects.contains_key(id.as_str()))
            .cloned()
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        let fetched = knowledge::enabled_versions_in_tx(tx, &missing).await?;
        for id in missing {
            let version = fetched.get(&id).copied();
            self.enabled_objects.insert(id, version);
        }
        Ok(())
    }

    // 整对象 ("") 或精确 entry_path 已被本事务内游走证明无过期与无未知依赖。
    pub(super) fn is_selection_clean(&self, object_id: &str, version: u64, path: &str) -> bool {
        self.clean_selections
            .contains(&(object_id.to_owned(), version, path.to_owned()))
            || self
                .clean_selections
                .contains(&(object_id.to_owned(), version, String::new()))
    }
}

pub(in crate::use_cases) async fn walk_selected_required_batch_in_tx(
    tx: &mut AppTx<'_>,
    space: &str,
    roots: &[DependencySelection],
) -> Result<DependencyVerdict> {
    let mut cache = WalkTxCache::default();
    walk_selected_required_cached_in_tx(tx, space, roots, &mut cache).await
}

pub(super) async fn walk_required_cached_in_tx(
    tx: &mut AppTx<'_>,
    space: &str,
    roots: &[(String, u64)],
    cache: &mut WalkTxCache,
) -> Result<DependencyVerdict> {
    let selections: Vec<_> = roots
        .iter()
        .cloned()
        .map(DependencySelection::from)
        .collect();
    walk_selected_required_cached_in_tx(tx, space, &selections, cache).await
}

// 批量层序依赖游走（带单事务缓存）：与 dependency_validation::walk_selected_required_in_tx 语义完全等价，
// 合并 mapping_state 与依赖读取，并在展开下层前优先用已取回的有效依赖行直接解析规范 entry_path。
pub(super) async fn walk_selected_required_cached_in_tx(
    tx: &mut AppTx<'_>,
    space: &str,
    roots: &[DependencySelection],
    cache: &mut WalkTxCache,
) -> Result<DependencyVerdict> {
    if roots.len() > 200 {
        return Err(Error::new("payload_limit"));
    }
    let mut verdict = DependencyVerdict::default();
    let mut visited: HashSet<DependencySelection> = roots.iter().cloned().collect();
    let mut frontier = roots.to_vec();
    while !frontier.is_empty() {
        let frontier_owners: Vec<(String, u64)> = frontier
            .iter()
            .map(|sel| (sel.object_id.clone(), sel.version))
            .collect();
        cache.ensure_owners_in_tx(tx, &frontier_owners).await?;
        let mut complete_owners = Vec::new();
        let mut seen_complete = HashSet::new();
        for owner in &frontier {
            let key = (owner.object_id.clone(), owner.version);
            if cache.complete.contains(&key) {
                if seen_complete.insert(key.clone()) {
                    complete_owners.push(key);
                }
            } else {
                verdict
                    .unknown
                    .push((owner.object_id.clone(), owner.version));
            }
        }
        let mut rows: Vec<DependencyRow> = Vec::new();
        for key in &complete_owners {
            if let Some(owner_rows) = cache.dep_rows.get(key) {
                for row in owner_rows {
                    if frontier.iter().any(|sel| {
                        sel.object_id == row.owner_id
                            && sel.version == row.owner_version
                            && (sel.path.is_empty() || sel.path == row.entry_path)
                    }) {
                        rows.push(row.clone());
                    }
                }
            }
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
        cache
            .ensure_source_versions_in_tx(tx, space, &platform_ids)
            .await?;
        cache.ensure_enabled_objects_in_tx(tx, &object_ids).await?;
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
            let live = if kind == "platform" {
                cache.source_versions.get(&row.target_id).copied().flatten()
            } else {
                cache.enabled_objects.get(&row.target_id).copied().flatten()
            };
            let mut valid = live == Some(row.target_revision);
            if !valid && !row.target_fingerprint.is_empty() {
                let cache_key = (kind.to_owned(), row.target_id.clone());
                let body = if let Some(cached) = cache.bodies.get(&cache_key) {
                    cached.clone()
                } else {
                    let loaded = if kind == "platform" {
                        ingestion::current_source_body_in_tx(tx, space, &row.target_id)
                            .await?
                            .map(Value::String)
                    } else {
                        knowledge::enabled_body_in_tx(tx, &row.target_id).await?
                    };
                    cache.bodies.insert(cache_key, loaded.clone());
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
            // 提前批量读取下层映射与有效依赖：多数规范 path（如表 ddl）可直接从已取回依赖行命中，
            // 省去单独的 SELECT DISTINCT entry_path 往返；未命中者回退精确解析。
            let next_owners: Vec<(String, u64)> = to_resolve
                .iter()
                .map(|sel| (sel.object_id.clone(), sel.version))
                .collect();
            cache.ensure_owners_in_tx(tx, &next_owners).await?;
            let mut resolved_map: HashMap<DependencySelection, Option<DependencySelection>> =
                HashMap::with_capacity(to_resolve.len());
            let mut unresolved = Vec::new();
            for sel in to_resolve {
                let hit_indexed = sel.path.is_empty()
                    || cache
                        .dep_rows
                        .get(&(sel.object_id.clone(), sel.version))
                        .is_some_and(|rows| rows.iter().any(|row| row.entry_path == sel.path));
                if hit_indexed {
                    resolved_map.insert(sel.clone(), Some(sel));
                } else {
                    unresolved.push(sel);
                }
            }
            if !unresolved.is_empty() {
                let fallback = resolve_selections_exact_in_tx(tx, &unresolved).await?;
                for (sel, item) in unresolved.into_iter().zip(fallback) {
                    resolved_map.insert(sel, item);
                }
            }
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
    if verdict.stale.is_empty() && verdict.unknown.is_empty() {
        for sel in visited {
            cache
                .clean_selections
                .insert((sel.object_id, sel.version, sel.path));
        }
    }
    Ok(verdict)
}
