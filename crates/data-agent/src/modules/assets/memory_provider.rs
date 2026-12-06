use crate::{
    contracts,
    types::{Error, Result},
};
use serde_json::Value;

pub fn enabled() -> bool {
    std::env::var("DATA_AGENT_MEMORY_URL").is_ok_and(|v| !v.is_empty())
}

pub fn index_target() -> String {
    std::env::var("DATA_AGENT_MEMORY_INDEX_TARGET").unwrap_or_else(|_| "default".to_owned())
}

// 进程级共享客户端：复用连接池与 TLS 上下文，每次请求独立设置超时。
fn shared_client() -> Option<&'static reqwest::Client> {
    static CLIENT: std::sync::OnceLock<Option<reqwest::Client>> = std::sync::OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .pool_max_idle_per_host(16)
                .pool_idle_timeout(std::time::Duration::from_secs(90))
                .tcp_nodelay(true)
                .build()
                .ok()
        })
        .as_ref()
}

pub async fn call(
    path: &str,
    request_schema: &str,
    response_schema: &str,
    input: &Value,
) -> Result<Value> {
    contracts::validate(request_schema, input)?;
    let url = reqwest::Url::parse(
        &std::env::var("DATA_AGENT_MEMORY_URL").map_err(|_| Error::new("memory_unavailable"))?,
    )
    .map_err(|_| Error::new("invalid_input"))?;
    if !crate::upstream::http_allowed(&url)? {
        return Err(Error::new("invalid_input"));
    }
    let token =
        std::env::var("DATA_AGENT_INTERNAL_TOKEN").map_err(|_| Error::new("memory_unavailable"))?;
    let client = shared_client().ok_or(Error::new("memory_unavailable"))?;
    let response = client
        .post(url.join(path).map_err(|_| Error::new("invalid_input"))?)
        .timeout(std::time::Duration::from_secs(if path == "/extract" {
            360
        } else {
            45
        }))
        .bearer_auth(token)
        .json(input)
        .send()
        .await
        .map_err(|_| Error::new("memory_unavailable"))?;
    let status = response.status();
    let bytes = response
        .bytes()
        .await
        .map_err(|_| Error::new("memory_unavailable"))?;
    if bytes.len() > 100000 {
        return Err(Error::new("memory_unavailable"));
    }
    let value: Value =
        serde_json::from_slice(&bytes).map_err(|_| Error::new("memory_unavailable"))?;
    if !status.is_success() {
        return Err(Error::new(match value["error"].as_str() {
            Some("budget_exhausted") => "budget_exhausted",
            Some("memory_busy") if status == reqwest::StatusCode::SERVICE_UNAVAILABLE => {
                "memory_busy"
            }
            Some("memory_extraction_empty") => "memory_extraction_empty",
            Some("memory_operation_unknown") => "memory_operation_unknown",
            Some("idempotency_conflict") => "idempotency_conflict",
            _ => "memory_unavailable",
        }));
    }
    contracts::validate(response_schema, &value)?;
    Ok(value)
}
