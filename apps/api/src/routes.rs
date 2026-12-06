use crate::{
    State,
    request::{ContractBody, ContractQuery, RawContractBody, ValidatedRawBody, request_contracts},
};
use axum::{
    Json,
    extract::{Path, Query, State as AxumState},
    http::{HeaderMap, StatusCode, header},
    response::IntoResponse,
};
use data_agent::{
    contracts::generated::*,
    modules::access,
    persistence::AppTx,
    types::{AccessContext, Error, id},
    use_cases,
};
use serde_json::{Value, json};
use std::collections::HashMap;
request_contracts!(
    CreateConversation,
    HistoryQuery,
    MessageInput,
    SnapshotRequest,
    ToolInvocation,
    AppendOutput,
    FinishRun,
    RefreshRunContext,
    ReadCheckpoint,
    ModelAttempt,
    ReserveModelCall,
    SendModelCall,
    FinalizeModelCall,
    CancelRun,
);

pub(crate) type ResponseResult = Result<axum::response::Response, (StatusCode, Json<Value>)>;
pub(crate) fn failure(error: Error) -> (StatusCode, Json<Value>) {
    let request_id = id();
    eprintln!(
        "request_rejected request_id={} code={}",
        request_id, error.code
    );
    let status = match error.code {
        "invalid_input"
        | "invalid_cursor"
        | "skill_line_too_long"
        | "invalid_model_endpoint"
        | "model_capacity_invalid" => StatusCode::BAD_REQUEST,
        "forbidden" => StatusCode::FORBIDDEN,
        "unauthenticated" => StatusCode::UNAUTHORIZED,
        "not_available" => StatusCode::NOT_FOUND,
        "unavailable"
        | "upstream_failed"
        | "source_unavailable"
        | "source_interrupted"
        | "vector_unconfigured"
        | "vector_unavailable"
        | "memory_busy"
        | "memory_unavailable"
        | "embedding_unavailable" => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::CONFLICT,
    };
    (
        status,
        Json(
            json!({"code":error.code,"message":error.message.as_deref().unwrap_or(error.code),"request_id":request_id,"retryable":matches!(error.code,"unavailable"|"memory_busy"|"memory_unavailable")}),
        ),
    )
}
pub(crate) fn success<T: serde::de::DeserializeOwned + serde::Serialize>(
    _schema: &str,
    value: Value,
) -> ResponseResult {
    #[cfg(debug_assertions)]
    data_agent::contracts::validate(_schema, &value).map_err(failure)?;
    wire_response::<T>(value)
}

pub(crate) fn wire_response<T: serde::de::DeserializeOwned + serde::Serialize>(
    value: Value,
) -> ResponseResult {
    let body = T::deserialize(value).map_err(|_| failure(Error::new("invalid_input")))?;
    Ok(Json(body).into_response())
}

/// 经 JSON Schema 运行时校验后直接序列化 BTreeMap Value，避免大响应体经生成结构体二次编解码。
pub(crate) fn validated_json_response(schema: &str, value: Value) -> ResponseResult {
    data_agent::contracts::validate(schema, &value).map_err(failure)?;
    Ok(Json(value).into_response())
}

pub(crate) fn strip_null_optional_data_tool_outcome(value: &mut Value) {
    if let Some(obj) = value.as_object_mut()
        && obj.get("context_reset").is_some_and(Value::is_null)
    {
        obj.remove("context_reset");
    }
}

pub(crate) fn strip_null_optional_query_results(value: &mut Value) {
    if let Some(columns) = value
        .get_mut("statistics")
        .and_then(|stats| stats.get_mut("columns"))
        .and_then(Value::as_array_mut)
    {
        for col in columns {
            if let Some(obj) = col.as_object_mut() {
                if obj.get("min").is_some_and(Value::is_null) {
                    obj.remove("min");
                }
                if obj.get("max").is_some_and(Value::is_null) {
                    obj.remove("max");
                }
            }
        }
    }
}

pub(crate) fn strip_null_optional_report_view(value: &mut Value) {
    if let Some(charts) = value.get_mut("chart_results").and_then(Value::as_array_mut) {
        for chart in charts {
            strip_null_optional_query_results(chart);
        }
    }
    if let Some(evidence) = value
        .get_mut("report")
        .and_then(|report| report.get_mut("evidence"))
        .and_then(Value::as_array_mut)
    {
        for item in evidence {
            if let Some(conditions) = item.get_mut("conditions").and_then(Value::as_object_mut) {
                match conditions.get_mut("semantic_resolution") {
                    Some(Value::Null) => {
                        conditions.remove("semantic_resolution");
                    }
                    Some(Value::Object(res))
                        if res.get("adoption_message_id").is_some_and(Value::is_null) =>
                    {
                        res.remove("adoption_message_id");
                    }
                    _ => {}
                }
            }
        }
    }
}

macro_rules! respond {
    ($schema:ident, $body:expr $(,)?) => {
        $crate::routes::success::<data_agent::contracts::generated::$schema>(
            stringify!($schema),
            $body,
        )
    };
}
pub(crate) use respond;

pub(crate) fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
}
pub(crate) fn session_cookie(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .find_map(|part| part.trim().strip_prefix("data_agent_session="))
}
// Bearer仍是开发/CLI直连凭据；浏览器Cookie只承载随机会话令牌，吊销即失效。
pub(crate) async fn user(state: &State, headers: &HeaderMap) -> Result<AccessContext, Error> {
    if let Some(token) = bearer(headers) {
        return state.identities.resolve(token);
    }
    let token = session_cookie(headers).ok_or(Error::new("unauthenticated"))?;
    let hash = access::session_token_hash(token);
    let session = access::resolve_session(&state.pool, &hash)
        .await?
        .ok_or(Error::new("unauthenticated"))?;
    Ok(AccessContext {
        user_id: session.user_id,
        space_id: session.space_id,
        request_id: id(),
        table_access: None,
    })
}
// run_id -> (conversation_id, message_id, owner_id, space_id, request_id) 为创建期不可变外键绑定，
// 不含任何可撤权权限、deleted、租约或 TTL 状态；后续业务事务仍实时核验会话/运行/目录权限。
fn cached_run_context(token: &str, run: &str) -> Option<use_cases::deliver_run::RunContext> {
    run_context_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&(token.to_owned(), run.to_owned()))
        .cloned()
}

fn cache_run_context(token: &str, run: &str, ctx: &use_cases::deliver_run::RunContext) {
    let mut guard = run_context_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if guard.len() >= 512 {
        guard.clear();
    }
    guard.insert((token.to_owned(), run.to_owned()), ctx.clone());
}

fn run_context_cache()
-> &'static std::sync::Mutex<HashMap<(String, String), use_cases::deliver_run::RunContext>> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<HashMap<(String, String), use_cases::deliver_run::RunContext>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

pub(crate) async fn internal_run_context(
    state: &State,
    headers: &HeaderMap,
    run: &str,
) -> Result<use_cases::deliver_run::RunContext, Error> {
    if bearer(headers) != Some(state.internal_token.as_str()) {
        return Err(Error::new("unauthenticated"));
    }
    if let Some(cached) = cached_run_context(&state.internal_token, run) {
        return Ok(cached);
    }
    let loaded = use_cases::deliver_run::run_context(&state.pool, run).await?;
    cache_run_context(&state.internal_token, run, &loaded);
    Ok(loaded)
}

pub(crate) async fn internal_for_run(
    state: &State,
    headers: &HeaderMap,
    run: &str,
) -> Result<AccessContext, Error> {
    Ok(internal_run_context(state, headers, run).await?.context)
}

pub(crate) async fn semantic_user(
    state: &State,
    headers: &HeaderMap,
) -> Result<AccessContext, Error> {
    use_cases::knowledge::catalog_context(&user(state, headers).await?).await
}

pub(crate) async fn catalog_user(
    state: &State,
    headers: &HeaderMap,
) -> Result<AccessContext, Error> {
    use_cases::knowledge::catalog_reader(&user(state, headers).await?).await
}

const SESSION_TTL_SECONDS: i64 = 7 * 24 * 3600;
// 登录凭据只走一次Bearer验证；成功后签发随机会话令牌，Cookie不再携带原始凭据。
pub async fn login(AxumState(state): AxumState<State>, headers: HeaderMap) -> impl IntoResponse {
    match login_session(&state, &headers).await {
        Ok((token, user_id, space_id)) => {
            let mut cookie = format!(
                "data_agent_session={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age={SESSION_TTL_SECONDS}"
            );
            if state.cookie_secure {
                cookie.push_str("; Secure");
            }
            (
                StatusCode::OK,
                [(header::SET_COOKIE, cookie)],
                Json(json!({"state":"authenticated","user_id":user_id,"space_id":space_id,"space_name":access::space_name(),"model_label":model_label(&state)})),
            )
                .into_response()
        }
        Err(e) => failure(e).into_response(),
    }
}
async fn login_session(
    state: &State,
    headers: &HeaderMap,
) -> Result<(String, String, String), Error> {
    let context = state
        .identities
        .resolve(bearer(headers).ok_or(Error::new("unauthenticated"))?)?;
    let token = access::issue_session_token()?;
    let mut tx = AppTx::begin(&state.pool).await?;
    access::create_session_in_tx(
        &mut tx,
        &context,
        &access::session_token_hash(&token),
        SESSION_TTL_SECONDS,
    )
    .await?;
    tx.commit().await?;
    Ok((token, context.user_id, context.space_id))
}
pub async fn create(
    AxumState(state): AxumState<State>,
    headers: HeaderMap,
    ContractBody { value: input, .. }: ContractBody<CreateConversation>,
) -> ResponseResult {
    let context = user(&state, &headers).await.map_err(failure)?;
    use_cases::receive_message::create_conversation(&state.pool, &context, input)
        .await
        .map_err(failure)
        .and_then(|value| validated_json_response("ConversationReceipt", value))
}
pub async fn message(
    AxumState(state): AxumState<State>,
    headers: HeaderMap,
    Path(cid): Path<String>,
    ContractBody { value: input, .. }: ContractBody<MessageInput>,
) -> ResponseResult {
    let context = user(&state, &headers).await.map_err(failure)?;
    use_cases::receive_message::receive_message(
        &state.pool,
        &context,
        &cid,
        input,
        state.model_profile.as_ref(),
    )
    .await
    .map_err(failure)
    .and_then(|value| validated_json_response("MessageReceipt", value))
}
pub async fn history(
    AxumState(state): AxumState<State>,
    headers: HeaderMap,
    ContractQuery(query): ContractQuery<HistoryQuery>,
) -> ResponseResult {
    let context = user(&state, &headers).await.map_err(failure)?;
    use_cases::read_conversation::list_history(
        &state.pool,
        &context,
        query.before_id.as_deref(),
        query.q.as_deref().unwrap_or(""),
    )
    .await
    .map_err(failure)
    .map(|value| Json(value).into_response())
}
pub async fn snapshot(
    AxumState(state): AxumState<State>,
    headers: HeaderMap,
    Path(cid): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> ResponseResult {
    let context = semantic_user(&state, &headers).await.map_err(failure)?;
    let before = query
        .get("before_seq")
        .map(|s| data_agent::types::epoch(s))
        .transpose()
        .map_err(failure)?;
    let after = query
        .get("after_seq")
        .map(|s| data_agent::types::epoch(s))
        .transpose()
        .map_err(failure)?;
    if before.is_some() && after.is_some() {
        return Err(failure(Error::new("invalid_input")));
    }
    let value =
        use_cases::read_conversation::read_page(&state.pool, &context, &cid, before, after, None)
            .await
            .map_err(failure)?;
    validated_json_response("Snapshot", value)
}
pub async fn refresh_snapshot(
    AxumState(state): AxumState<State>,
    headers: HeaderMap,
    Path(cid): Path<String>,
    ContractBody { value: request, .. }: ContractBody<SnapshotRequest>,
) -> ResponseResult {
    let context = semantic_user(&state, &headers).await.map_err(failure)?;
    let before = request
        .before_seq
        .as_deref()
        .map(data_agent::types::epoch)
        .transpose()
        .map_err(failure)?;
    let after = request
        .after_seq
        .as_deref()
        .map(data_agent::types::epoch)
        .transpose()
        .map_err(failure)?;
    use_cases::read_conversation::read_page(
        &state.pool,
        &context,
        &cid,
        before,
        after,
        Some(&request.loaded_outputs),
    )
    .await
    .map_err(failure)
    .and_then(|value| validated_json_response("SnapshotRefresh", value))
}

pub async fn run_steps(
    AxumState(state): AxumState<State>,
    headers: HeaderMap,
    Path((cid, run_id)): Path<(String, String)>,
) -> ResponseResult {
    let context = semantic_user(&state, &headers).await.map_err(failure)?;
    use_cases::read_conversation::run_steps(&state.pool, &context, &cid, &run_id)
        .await
        .map_err(failure)
        .map(|steps| Json(steps).into_response())
}

pub async fn register(
    AxumState(state): AxumState<State>,
    headers: HeaderMap,
    ContractBody { value: input, .. }: ContractBody<ToolInvocation>,
) -> ResponseResult {
    let run = internal_run_context(&state, &headers, &input.run_id)
        .await
        .map_err(failure)?;
    use_cases::invoke_tool::register_tool_with_cid(
        &state.pool,
        &run.context,
        &run.conversation_id,
        &input,
    )
    .await
    .map_err(failure)
    .and_then(|value| respond!(OperationReceipt, value))
}
pub async fn tool(
    AxumState(state): AxumState<State>,
    headers: HeaderMap,
    ContractBody { value: input, .. }: ContractBody<ToolInvocation>,
) -> ResponseResult {
    let run = internal_run_context(&state, &headers, &input.run_id)
        .await
        .map_err(failure)?;
    use_cases::invoke_tool::invoke_tool_with_cid(
        &state.pool,
        &run.context,
        &run.conversation_id,
        input,
    )
    .await
    .map_err(failure)
    .and_then(|value| respond!(ToolOutcome, value))
}
pub async fn output(
    AxumState(state): AxumState<State>,
    headers: HeaderMap,
    ContractBody { value: input, .. }: ContractBody<AppendOutput>,
) -> ResponseResult {
    let run = internal_run_context(&state, &headers, &input.run_id)
        .await
        .map_err(failure)?;
    use_cases::finish_run::append_output_with_cid(
        &state.pool,
        &run.context,
        &run.conversation_id,
        input,
    )
    .await
    .map_err(failure)
    .and_then(|value| validated_json_response("OutputReceipt", value))
}
pub async fn finish(
    AxumState(state): AxumState<State>,
    headers: HeaderMap,
    ValidatedRawBody { header: input, raw }: ValidatedRawBody<
        use_cases::finish_run::FinishRunHeader,
    >,
) -> ResponseResult {
    let run = internal_run_context(&state, &headers, &input.run_id)
        .await
        .map_err(failure)?;
    let context = use_cases::knowledge::catalog_context(&run.context)
        .await
        .map_err(failure)?;
    use_cases::finish_run::finish_run_raw_with_cid(
        &state.pool,
        &context,
        &run.conversation_id,
        input,
        raw,
    )
    .await
    .map_err(failure)
    .and_then(|value| validated_json_response("FinishReceipt", value))
}
pub async fn refresh_context(
    AxumState(state): AxumState<State>,
    headers: HeaderMap,
    ContractBody { value: input, .. }: ContractBody<RefreshRunContext>,
) -> ResponseResult {
    let run = internal_run_context(&state, &headers, &input.run_id)
        .await
        .map_err(failure)?;
    use_cases::deliver_run::refresh_context_with_cid(
        &state.pool,
        &run.context,
        &run.conversation_id,
        input,
    )
    .await
    .map_err(failure)
    .and_then(|value| respond!(WorkspaceContext, value))
}
pub async fn read_checkpoint(
    AxumState(state): AxumState<State>,
    headers: HeaderMap,
    ContractBody { value: input, .. }: ContractBody<ReadCheckpoint>,
) -> ResponseResult {
    if bearer(&headers) != Some(state.internal_token.as_str()) {
        return Err(failure(Error::new("unauthenticated")));
    }
    let checkpoint = use_cases::deliver_run::read_delivery_checkpoint(
        &state.pool,
        &input.run_id,
        &input.lease_epoch,
    )
    .await
    .map_err(failure)?;
    // 宿主签发的是持久 JSON 的字节指纹。保持相同序列化，供 Bridge 核对原检查点。
    #[cfg(debug_assertions)]
    data_agent::contracts::validate("Checkpoint", &checkpoint).map_err(failure)?;
    Ok(Json(checkpoint).into_response())
}
async fn model(
    state: State,
    headers: HeaderMap,
    input: ModelAttempt,
    settle: bool,
) -> ResponseResult {
    let run = internal_run_context(&state, &headers, &input.run_id)
        .await
        .map_err(failure)?;
    use_cases::model_calls::mock_attempt_with_cid(
        &state.pool,
        &run.context,
        &run.conversation_id,
        &input.run_id,
        &input.lease_epoch,
        &input.call_attempt_id,
        settle,
    )
    .await
    .map_err(failure)
    .and_then(|value| validated_json_response("ModelReceipt", value))
}
pub async fn issue(
    AxumState(state): AxumState<State>,
    headers: HeaderMap,
    ContractBody { value: input, .. }: ContractBody<ModelAttempt>,
) -> ResponseResult {
    model(state, headers, input, false).await
}
pub async fn settle(
    AxumState(state): AxumState<State>,
    headers: HeaderMap,
    ContractBody { value: input, .. }: ContractBody<ModelAttempt>,
) -> ResponseResult {
    model(state, headers, input, true).await
}

pub async fn identity(AxumState(state): AxumState<State>, headers: HeaderMap) -> ResponseResult {
    let context = user(&state, &headers).await.map_err(failure)?;
    validated_json_response(
        "Identity",
        json!({"user_id":context.user_id,"space_id":context.space_id,"space_name":access::space_name(),"model_label":model_label(&state)}),
    )
}
// 登出先吊销服务端会话再清Cookie；已捕获旧Cookie的请求立即401。
pub async fn logout(AxumState(state): AxumState<State>, headers: HeaderMap) -> impl IntoResponse {
    if let Some(token) = session_cookie(&headers) {
        let hash = access::session_token_hash(token);
        let result = async {
            let mut tx = AppTx::begin(&state.pool).await?;
            access::revoke_session_in_tx(&mut tx, &hash).await?;
            tx.commit().await
        }
        .await;
        if let Err(e) = result {
            return failure(e).into_response();
        }
    }
    // 无会话Cookie的登出保持幂等：只回清Cookie响应。
    let mut cookie = "data_agent_session=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0".to_owned();
    if state.cookie_secure {
        cookie.push_str("; Secure");
    }
    (
        [(header::SET_COOKIE, cookie)],
        Json(json!({"state":"logged_out"})),
    )
        .into_response()
}

fn model_label(state: &State) -> &'static str {
    match state
        .model_profile
        .as_ref()
        .map(|profile| profile.model_id.as_str())
    {
        Some("deepseek-v4-pro") => "DeepSeek V4 Pro",
        Some(_) => "DeepSeek Flash",
        None => "本地模拟模型",
    }
}

pub async fn reserve_model(
    AxumState(state): AxumState<State>,
    headers: HeaderMap,
    ContractBody { value: input, .. }: ContractBody<ReserveModelCall>,
) -> ResponseResult {
    let run = internal_run_context(&state, &headers, &input.run_id)
        .await
        .map_err(failure)?;
    use_cases::model_calls::reserve_with_cid(&state.pool, &run.context, &run.conversation_id, input)
        .await
        .map_err(failure)
        .and_then(|value| validated_json_response("ModelCallReceipt", value))
}
pub async fn send_model(
    AxumState(state): AxumState<State>,
    headers: HeaderMap,
    ContractBody { value: input, .. }: ContractBody<SendModelCall>,
) -> ResponseResult {
    let run = internal_run_context(&state, &headers, &input.run_id)
        .await
        .map_err(failure)?;
    use_cases::model_calls::send_with_cid(&state.pool, &run.context, &run.conversation_id, input)
        .await
        .map_err(failure)
        .and_then(|value| validated_json_response("ModelCallReceipt", value))
}
pub async fn finalize_model(
    AxumState(state): AxumState<State>,
    headers: HeaderMap,
    ContractBody { value: input, .. }: ContractBody<FinalizeModelCall>,
) -> ResponseResult {
    let run = internal_run_context(&state, &headers, &input.run_id)
        .await
        .map_err(failure)?;
    use_cases::model_calls::finalize_with_cid(
        &state.pool,
        &run.context,
        &run.conversation_id,
        input,
    )
    .await
    .map_err(failure)
    .and_then(|value| validated_json_response("ModelCallReceipt", value))
}

fn shared_bridge_client() -> Option<&'static reqwest::Client> {
    static CLIENT: std::sync::OnceLock<Option<reqwest::Client>> = std::sync::OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(std::time::Duration::from_secs(2))
                .pool_max_idle_per_host(16)
                .pool_idle_timeout(std::time::Duration::from_secs(90))
                .tcp_nodelay(true)
                .build()
                .ok()
        })
        .as_ref()
}

pub async fn cancel_run(
    AxumState(state): AxumState<State>,
    headers: HeaderMap,
    Path(cid): Path<String>,
    RawContractBody {
        value: input,
        raw: body,
    }: RawContractBody<CancelRun>,
) -> ResponseResult {
    let context = user(&state, &headers).await.map_err(failure)?;
    let receipt = use_cases::cancel_run::cancel(&state.pool, &context, &cid, &input)
        .await
        .map_err(failure)?;
    // 本地终态先提交，进程通知失败也不能恢复运行或释放未知模型预留。
    if receipt["state"] == "cancelled"
        && let Ok(url) = std::env::var("DATA_AGENT_BRIDGE_URL")
    {
        let parsed = reqwest::Url::parse(&url).map_err(|_| failure(Error::new("invalid_input")))?;
        if !data_agent::upstream::http_allowed(&parsed).map_err(failure)? {
            return Err(failure(Error::new("invalid_input")));
        }
        let client = shared_bridge_client().ok_or_else(|| failure(Error::new("unavailable")))?;
        let notification = client
            .post(format!("{url}/cancel-run"))
            .bearer_auth(state.internal_token.as_str())
            .json(&body)
            .send()
            .await;
        if !matches!(notification, Ok(response) if response.status().is_success()) {
            eprintln!("cancel_notification_unconfirmed run={}", input.run_id);
        }
    }
    validated_json_response("CancelReceipt", receipt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use data_agent::contracts::generated::{ChatMessage, DataToolOutcome};

    #[tokio::test]
    async fn wire_responses_preserve_presence_and_filter_internal_fields() {
        let response = wire_response::<ChatMessage>(json!({
            "role":"user","text":"合成输入","attempt_id":null,"committed":true,
            "message_id":null,"output_id":null,"private":"internal",
        }))
        .unwrap();
        let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap(),
            json!({"role":"user","text":"合成输入","attempt_id":null,"committed":true}),
        );

        let task = json!({"id":"task","condition_version":"2","decision_state_version":2});
        let response = respond!(WorkspaceTask, task.clone()).unwrap();
        let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), task);
    }

    #[tokio::test]
    async fn tool_response_map_has_stable_wire_order() {
        let tool = json!({"operation_id":"tool","tool_name":"search_knowledge","data":{"c":3,"a":1,"b":2}});
        for _ in 0..16 {
            let response = wire_response::<DataToolOutcome>(tool.clone()).unwrap();
            let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
            assert!(
                std::str::from_utf8(&bytes)
                    .unwrap()
                    .contains(r#""data":{"a":1,"b":2,"c":3}"#)
            );
        }
    }
}
