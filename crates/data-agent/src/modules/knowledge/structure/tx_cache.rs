use super::{CurrentTableBinding, columns, store, table_dependencies, validate_bindings};
use crate::{
    modules::knowledge::dependency_index::{
        DependencyRow, DependencySelection, content_fingerprint, register_table_binding_in_tx,
        selected_dependencies_in_tx,
    },
    persistence::AppTx,
    types::{AccessContext, Error, Result, epoch},
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};

// 单只读事务内复用的表 DDL 绑定与依赖行缓存：随事务提交即丢弃，绝不跨请求缓存权限或版本。
#[derive(Default)]
pub struct TableBindingTxCache {
    tables: HashMap<String, std::result::Result<(Value, String, bool), &'static str>>,
    selected_deps: HashMap<(String, u64, String), Vec<DependencyRow>>,
}

impl TableBindingTxCache {
    // 复用同一事务内依赖游走已取回的有效依赖行，避免结构装配再次查询 knowledge_dependencies。
    pub fn seed_owner_dependencies(
        &mut self,
        objects: &[&Value],
        complete_owners: &HashSet<(String, u64)>,
        owner_rows: &HashMap<(String, u64), Vec<DependencyRow>>,
    ) {
        for object in objects {
            let Some(object_id) = object["id"].as_str() else {
                continue;
            };
            let Ok(version) = epoch(object["version"].as_str().unwrap_or("")) else {
                continue;
            };
            let owner_key = (object_id.to_owned(), version);
            if !complete_owners.contains(&owner_key) {
                continue;
            }
            let Some(all_rows) = owner_rows.get(&owner_key) else {
                continue;
            };
            for entry in object["entries"].as_array().into_iter().flatten() {
                let structure = &entry["effective_structure"];
                if structure.is_null() || structure["kind"] == "query_example" {
                    continue;
                }
                let path = entry["path"].as_str().unwrap_or("").to_owned();
                let sel_key = (object_id.to_owned(), version, path.clone());
                self.selected_deps.entry(sel_key).or_insert_with(|| {
                    all_rows
                        .iter()
                        .filter(|row| path.is_empty() || row.entry_path == path)
                        .cloned()
                        .collect()
                });
            }
        }
    }

    pub async fn prefetch_in_tx(
        &mut self,
        tx: &mut AppTx<'_>,
        ctx: &AccessContext,
        objects: &[&Value],
    ) -> Result<()> {
        let mut selections = Vec::new();
        let mut seen_sel = HashSet::new();
        let mut table_ids = Vec::new();
        let mut seen_tables = HashSet::new();
        for object in objects {
            let Some(object_id) = object["id"].as_str() else {
                continue;
            };
            let Ok(version) = epoch(object["version"].as_str().unwrap_or("")) else {
                continue;
            };
            for entry in object["entries"].as_array().into_iter().flatten() {
                let structure = &entry["effective_structure"];
                if structure.is_null() || structure["kind"] == "query_example" {
                    continue;
                }
                let path = entry["path"].as_str().unwrap_or("").to_owned();
                let key = (object_id.to_owned(), version, path.clone());
                if !self.selected_deps.contains_key(&key) && seen_sel.insert(key.clone()) {
                    selections.push(DependencySelection {
                        object_id: key.0,
                        version: key.1,
                        path: key.2,
                    });
                }
                if structure["kind"] == "table" {
                    if !self.tables.contains_key(object_id)
                        && seen_tables.insert(object_id.to_owned())
                    {
                        table_ids.push(object_id.to_owned());
                    }
                } else {
                    for reference in table_dependencies(structure) {
                        if let Some(table_id) = reference["object_id"].as_str()
                            && !table_id.is_empty()
                            && !self.tables.contains_key(table_id)
                            && seen_tables.insert(table_id.to_owned())
                        {
                            table_ids.push(table_id.to_owned());
                        }
                    }
                }
            }
        }
        if !selections.is_empty() {
            for sel in &selections {
                self.selected_deps
                    .entry((sel.object_id.clone(), sel.version, sel.path.clone()))
                    .or_default();
            }
            for row in selected_dependencies_in_tx(tx, &selections, Some("required")).await? {
                if let Some(bucket) = self.selected_deps.get_mut(&(
                    row.owner_id.clone(),
                    row.owner_version,
                    row.entry_path.clone(),
                )) {
                    bucket.push(row);
                }
            }
        }
        if !table_ids.is_empty() {
            for (id, entry) in store::read_table_bindings_batch_in_tx(tx, ctx, &table_ids).await? {
                match entry {
                    Ok((mut table, ddl_plain_complete)) => {
                        let (names, complete) = columns(&table, &[]);
                        table["column_names"] = json!(names);
                        table["column_names_complete"] = json!(complete);
                        let ddl_fp = content_fingerprint("knowledge", &table, "ddl");
                        self.tables
                            .insert(id, Ok((table, ddl_fp, ddl_plain_complete)));
                    }
                    Err(code) => {
                        self.tables.insert(id, Err(code));
                    }
                }
            }
        }
        Ok(())
    }

    pub fn cached_table_versions(&self) -> Vec<(String, u64, bool)> {
        self.tables
            .iter()
            .filter_map(|(id, entry)| {
                let (table, _, ddl_plain_complete) = entry.as_ref().ok()?;
                let version = epoch(table["version"].as_str()?).ok()?;
                Some((id.clone(), version, *ddl_plain_complete))
            })
            .collect()
    }

    async fn table_in_tx(
        &mut self,
        tx: &mut AppTx<'_>,
        ctx: &AccessContext,
        id: &str,
    ) -> Result<(Value, String)> {
        if let Some(cached) = self.tables.get(id) {
            return match cached {
                Ok((table, ddl_fp, _)) => Ok((table.clone(), ddl_fp.clone())),
                Err(code) => Err(Error::new(code)),
            };
        }
        match store::read_table_binding_in_tx(tx, ctx, id, None).await {
            Ok(mut table) => {
                let (names, complete) = columns(&table, &[]);
                table["column_names"] = json!(names);
                table["column_names_complete"] = json!(complete);
                let ddl_fp = content_fingerprint("knowledge", &table, "ddl");
                self.tables
                    .insert(id.to_owned(), Ok((table.clone(), ddl_fp.clone(), false)));
                Ok((table, ddl_fp))
            }
            Err(error) if matches!(error.code, "not_available" | "invalid_input") => {
                self.tables.insert(id.to_owned(), Err(error.code));
                Err(error)
            }
            Err(error) => Err(error),
        }
    }

    async fn selected_deps_in_tx(
        &mut self,
        tx: &mut AppTx<'_>,
        selection: DependencySelection,
    ) -> Result<Vec<DependencyRow>> {
        let key = (
            selection.object_id.clone(),
            selection.version,
            selection.path.clone(),
        );
        if let Some(rows) = self.selected_deps.get(&key) {
            return Ok(rows.clone());
        }
        let rows = selected_dependencies_in_tx(tx, &[selection], Some("required")).await?;
        self.selected_deps.insert(key, rows.clone());
        Ok(rows)
    }

    fn ddl_fingerprint(&self, table_id: &str, table: &Value) -> String {
        if let Some(Ok((cached_table, fp, _))) = self.tables.get(table_id)
            && cached_table["version"] == table["version"]
        {
            return fp.clone();
        }
        content_fingerprint("knowledge", table, "ddl")
    }
}

pub async fn read_current_bindings_cached_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    object: &Value,
    cache: &mut TableBindingTxCache,
) -> Result<Vec<CurrentTableBinding>> {
    let mut bindings = Vec::new();
    for entry in object["entries"].as_array().into_iter().flatten() {
        let structure = &entry["effective_structure"];
        if structure.is_null() || structure["kind"] == "query_example" {
            continue;
        }
        let selection = DependencySelection {
            object_id: object["id"].as_str().unwrap_or("").to_owned(),
            version: epoch(object["version"].as_str().unwrap_or(""))?,
            path: entry["path"].as_str().unwrap_or("").to_owned(),
        };
        let rows = cache.selected_deps_in_tx(tx, selection).await?;
        let references = if structure["kind"] == "table" {
            vec![json!({"object_id":object["id"],"version":object["version"]})]
        } else {
            table_dependencies(structure)
        };
        for reference in references {
            let id = reference["object_id"].as_str().unwrap_or("");
            let registered_version = epoch(reference["version"].as_str().unwrap_or(""))?;
            let (table, table_ddl_fp) = cache.table_in_tx(tx, ctx, id).await?;
            let registered_fp = rows
                .iter()
                .find(|row| {
                    row.role == "table_binding"
                        && row.target_id == id
                        && row.target_revision == registered_version
                })
                .map(|row| row.target_fingerprint.clone())
                .filter(|fp| !fp.is_empty());
            let needs_registration = registered_fp.is_none();
            let fingerprint = if let Some(fp) = registered_fp {
                fp
            } else if table["version"] == reference["version"] {
                table_ddl_fp
            } else if let Some(ddl) =
                store::original_table_ddl_in_tx(tx, id, registered_version).await?
            {
                content_fingerprint(
                    "knowledge",
                    &json!({"entries":[{"path":"ddl","effective_value":ddl}]}),
                    "ddl",
                )
            } else {
                String::new()
            };
            let original_source = if fingerprint.is_empty() && structure["kind"] == "field" {
                store::field_binding_source_in_tx(
                    tx,
                    object["id"].as_str().unwrap_or(""),
                    epoch(object["version"].as_str().unwrap_or(""))?,
                )
                .await?
            } else {
                None
            };
            bindings.push(CurrentTableBinding {
                entry: entry.clone(),
                registered: reference,
                table,
                fingerprint,
                needs_registration,
                original_source,
            });
        }
    }
    Ok(bindings)
}

pub async fn validate_current_bindings_cached_in_tx(
    tx: &mut AppTx<'_>,
    ctx: &AccessContext,
    object: &Value,
    bindings: &[CurrentTableBinding],
    cache: &TableBindingTxCache,
) -> Result<Vec<Value>> {
    let mut references = Vec::new();
    for entry in object["entries"].as_array().into_iter().flatten() {
        let mut structure = entry["effective_structure"].clone();
        if structure.is_null() || structure["kind"] == "query_example" {
            continue;
        }
        let mut tables = BTreeMap::new();
        for binding in bindings.iter().filter(|b| b.entry["path"] == entry["path"]) {
            let id = binding.registered["object_id"].as_str().unwrap_or("");
            if binding.fingerprint.is_empty()
                || cache.ddl_fingerprint(id, &binding.table) != binding.fingerprint
            {
                return Err(Error::new("stale_knowledge"));
            }
            for key in ["table", "left_table", "right_table"] {
                if structure[key]["object_id"] == id {
                    structure[key]["version"] = binding.table["version"].clone();
                }
            }
            tables.insert(id.to_owned(), binding.table.clone());
            let reference = json!({"object_id":id,"version":binding.table["version"],"path":"ddl"});
            if !references.contains(&reference) {
                references.push(reference);
            }
        }
        validate_bindings(object, &structure, &tables)?;
        for binding in bindings.iter().filter(|b| {
            b.needs_registration
                && b.entry["path"] == entry["path"]
                && b.registered["object_id"] != object["id"]
        }) {
            register_table_binding_in_tx(
                tx,
                ctx,
                object,
                entry,
                &binding.registered,
                &binding.fingerprint,
            )
            .await?;
        }
    }
    Ok(references)
}
