use crate::types::{Error, Result};
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, OnceLock},
};

#[allow(clippy::all)]
#[path = "../../../packages/contracts/generated/boundary.rs"]
pub mod generated;

type Validator = std::result::Result<jsonschema::Validator, String>;

struct Contracts {
    schema: Arc<Value>,
    uri: String,
    // 所有 $defs 共享一份已预索引的 Registry，避免每个入口重复克隆和元校验整份契约文档。
    registry: jsonschema::Registry<'static>,
    validators: HashMap<String, OnceLock<Validator>>,
}

impl Contracts {
    fn load() -> std::result::Result<Self, String> {
        let schema: Arc<Value> = Arc::new(
            serde_json::from_str(include_str!("../../../packages/contracts/schema.json"))
                .map_err(|error| error.to_string())?,
        );
        // 整份契约文档在加载期执行一次完整元模式校验，确保所有 $defs 定义合法。
        jsonschema::meta::validate(&schema).map_err(|error| error.to_string())?;
        let uri = schema["$id"]
            .as_str()
            .filter(|uri| !uri.is_empty())
            .ok_or_else(|| "Contract schema must declare a non-empty $id".to_owned())?
            .to_owned();
        let registry = jsonschema::Registry::new()
            .add(uri.as_str(), Arc::clone(&schema))
            .map_err(|error| error.to_string())?
            .prepare()
            .map_err(|error| error.to_string())?;
        let validators = schema["$defs"]
            .as_object()
            .ok_or_else(|| "Contract definitions must be an object".to_owned())?
            .keys()
            .map(|name| (name.clone(), OnceLock::new()))
            .collect();
        Ok(Self {
            schema,
            uri,
            registry,
            validators,
        })
    }

    fn validator(&self, name: &str) -> Result<&jsonschema::Validator> {
        let slot = self
            .validators
            .get(name)
            .ok_or(Error::new("invalid_input"))?;
        slot.get_or_init(|| {
            let schema = serde_json::json!({
                "$schema": self.schema["$schema"],
                "$ref": format!("{}#/$defs/{name}", self.uri),
            });
            jsonschema::options()
                .with_registry(&self.registry)
                .should_validate_formats(true)
                .build(&schema)
                .map_err(|error| error.to_string())
        })
        .as_ref()
        .map_err(|error| {
            Error::new("unavailable").with_message(format!("Invalid contract {name}: {error}"))
        })
    }
}

static CONTRACTS: LazyLock<std::result::Result<Contracts, String>> = LazyLock::new(Contracts::load);

fn contracts() -> Result<&'static Contracts> {
    CONTRACTS
        .as_ref()
        .map_err(|error| Error::new("unavailable").with_message(error.clone()))
}

pub fn schema_definition(name: &str) -> Result<&'static Value> {
    contracts()?.schema["$defs"]
        .get(name)
        .ok_or(Error::new("invalid_input"))
}

// API 在监听前并行预热全部入口，确保每个契约定义合法且可用；Worker 仍按需编译。
pub fn initialize_validators() -> Result<()> {
    let contracts = contracts()?;
    let names: Vec<&str> = contracts.validators.keys().map(String::as_str).collect();
    if names.is_empty() {
        return Ok(());
    }
    let workers = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1)
        .min(names.len());
    if workers <= 1 {
        for name in names {
            contracts.validator(name)?;
        }
        return Ok(());
    }
    let chunk_size = names.len().div_ceil(workers);
    std::thread::scope(|scope| {
        let handles: Vec<_> = names
            .chunks(chunk_size)
            .map(|chunk| {
                scope.spawn(move || -> Result<()> {
                    for name in chunk {
                        contracts.validator(name)?;
                    }
                    Ok(())
                })
            })
            .collect();
        for handle in handles {
            handle.join().map_err(|_| {
                Error::new("unavailable").with_message("Contract validator warmup panicked".into())
            })??;
        }
        Ok(())
    })
}

pub fn validate(name: &str, value: &Value) -> Result<()> {
    if !contracts()?.validator(name)?.is_valid(value) {
        return Err(Error::new("invalid_input"));
    }
    Ok(())
}

pub fn decode_ref<T: DeserializeOwned>(name: &str, value: &Value) -> Result<T> {
    validate(name, value)?;
    T::deserialize(value).map_err(|_| Error::new("invalid_input"))
}

pub fn decode<T: DeserializeOwned>(name: &str, value: Value) -> Result<T> {
    validate(name, &value)?;
    serde_json::from_value(value).map_err(|_| Error::new("invalid_input"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn initialize_validators_warms_all_defs_and_enforces_rules() {
        initialize_validators().expect("all contract definitions should compile");
        assert!(validate("DoesNotExist", &json!({})).is_err());
        // 验证嵌套 $ref 与 format(date-time) 在共享 Registry 模式下照常生效。
        assert!(validate("CancelRun", &json!({"run_id": "run-1", "lease_epoch": "1"})).is_ok());
        assert!(validate("CancelRun", &json!({"run_id": "run-1"})).is_err());
        assert!(validate("CancelRun", &json!({})).is_err());
        assert!(
            validate(
                "SessionReceipt",
                &json!({"user_id": "alice", "space_id": "demo", "expires_at": "not-a-date"})
            )
            .is_err()
        );
    }
}
