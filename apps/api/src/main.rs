#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]
mod data_routes;
mod knowledge_impact_routes;
mod live_events;
mod model_routes;
mod query_export;
mod request;
mod routes;
mod semantic_routes;
mod skill_draft_routes;
use axum::{
    Router,
    routing::{get, post},
};
use data_agent::{modules::access::DevelopmentIdentity, persistence};
use sqlx::MySqlPool;
use std::{env, sync::Arc};
#[derive(Clone)]
pub struct State {
    pub pool: MySqlPool,
    pub identities: DevelopmentIdentity,
    pub internal_token: Arc<String>,
    pub model_profile: Option<data_agent::contracts::generated::ModelProfile>,
    pub cookie_secure: bool,
    live: live_events::LiveEvents,
}
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let space = data_agent::modules::access::default_space()?;
    let database_url = env::var("DATA_AGENT_DATABASE_URL")?;
    // 契约全量预热与数据库连接/迁移互不依赖，并行启动并在监听与使用契约前全部汇合。
    let ((), pool) = tokio::try_join!(
        async {
            tokio::task::spawn_blocking(data_agent::contracts::initialize_validators)
                .await
                .map_err(Box::<dyn std::error::Error>::from)?
                .map_err(Box::<dyn std::error::Error>::from)
        },
        async {
            persistence::connect(&database_url)
                .await
                .map_err(Box::<dyn std::error::Error>::from)
        }
    )?;
    let live = live_events::LiveEvents::start(&pool)?;
    let state = State {
        pool,
        identities: DevelopmentIdentity::from_config(
            &env::var("DATA_AGENT_MODE")?,
            &env::var("DATA_AGENT_DEV_IDENTITIES")?,
            &space,
        )?,
        internal_token: Arc::new(env::var("DATA_AGENT_INTERNAL_TOKEN")?),
        model_profile: env::var("DATA_AGENT_MODEL_PROFILE")
            .ok()
            .map(|text| {
                let value = serde_json::from_str(&text)
                    .map_err(|_| data_agent::types::Error::new("invalid_input"))?;
                data_agent::contracts::decode("ModelProfile", value)
            })
            .transpose()?,
        // HTTPS部署置1，为会话Cookie补Secure属性；本地HTTP默认关闭。
        cookie_secure: env::var("DATA_AGENT_COOKIE_SECURE")
            .map(|v| v == "1")
            .unwrap_or(false),
        live,
    };
    if state.internal_token.len() < 32 {
        return Err("internal token too short".into());
    }
    if let Some(profile) = &state.model_profile {
        data_agent::modules::runtime::configure_trial(&state.pool, profile).await?;
    }
    data_agent::use_cases::knowledge::initialize(&state.pool, &space).await?;
    let live = state.live.clone();
    let router = Router::new()
        .route(
            "/conversations/{cid}/runs/{run_id}/steps",
            get(routes::run_steps),
        )
        .route("/health", get(|| async { "ok" }))
        .route("/models", get(model_routes::catalog))
        .route("/model-configuration/access", get(model_routes::access))
        .route("/model-configuration", get(model_routes::configuration))
        .route("/model-services", post(model_routes::service))
        .route("/model-definitions", post(model_routes::definition))
        .route(
            "/model-configuration/default",
            post(model_routes::default_model),
        )
        .route("/internal/model/connection", post(model_routes::connection))
        .route(
            "/conversations/{cid}/model-selection",
            get(model_routes::read).post(model_routes::save),
        )
        .route(
            "/session",
            post(routes::login)
                .get(routes::identity)
                .delete(routes::logout),
        )
        .route("/conversations", post(routes::create).get(routes::history))
        .route(
            "/conversations/{id}",
            axum::routing::delete(data_routes::delete_conversation),
        )
        .route(
            "/conversations/{id}/tasks/{task}/cancel",
            post(data_routes::cancel_task),
        )
        .route(
            "/conversations/{id}/tasks/{task}/report",
            get(data_routes::analysis_report).post(data_routes::save_analysis_report),
        )
        .route(
            "/conversations/{id}/messages/{message}/withdraw",
            post(data_routes::withdraw),
        )
        .route("/conversations/{id}/messages", post(routes::message))
        .route("/conversations/{id}/cancel-run", post(routes::cancel_run))
        .route(
            "/conversations/{id}/snapshot",
            get(routes::snapshot).post(routes::refresh_snapshot),
        )
        .route("/conversations/{id}/events", get(live_events::conversation))
        .route("/workspace/events", get(live_events::workspace))
        .route("/internal/live-changes", post(live_events::receive))
        .route("/internal/tool-calls", post(routes::register))
        .route("/internal/tools", post(routes::tool))
        .route("/internal/outputs", post(routes::output))
        .route("/internal/finish", post(routes::finish))
        .route("/internal/checkpoints/read", post(routes::read_checkpoint))
        .route("/internal/context/refresh", post(routes::refresh_context))
        .route(
            "/internal/memory/model-calls",
            post(data_routes::memory_model_call),
        )
        .route("/internal/model/issue", post(routes::issue))
        .route("/internal/model/settle", post(routes::settle))
        .route("/internal/model/reserve", post(routes::reserve_model))
        .route("/internal/model/send", post(routes::send_model))
        .route("/internal/model/finalize", post(routes::finalize_model))
        .route(
            "/knowledge",
            get(data_routes::knowledge).post(data_routes::create_knowledge),
        )
        .route(
            "/knowledge/{id}",
            get(data_routes::read_knowledge).patch(data_routes::edit_knowledge),
        )
        .route(
            "/knowledge/{id}/entries",
            axum::routing::patch(data_routes::edit_knowledge_entries),
        )
        .route(
            "/knowledge/batch-entries",
            axum::routing::patch(data_routes::edit_knowledge_batch),
        )
        .route(
            "/knowledge/{id}/document",
            get(data_routes::read_document).patch(data_routes::edit_document),
        )
        .route(
            "/knowledge/{id}/lineage",
            get(knowledge_impact_routes::lineage),
        )
        .route(
            "/knowledge/{id}/maintenance-impact",
            get(knowledge_impact_routes::read),
        )
        .route(
            "/knowledge/{id}/{action}",
            post(data_routes::knowledge_action),
        )
        .route(
            "/knowledge/{id}/analysis-preference",
            post(data_routes::analysis_preference),
        )
        .route("/sources/{id}", get(data_routes::source))
        .route("/source-syncs", post(data_routes::sync))
        .route("/source-syncs/{sync}", get(data_routes::sync_progress))
        .route(
            "/knowledge-index/rebuilds",
            post(data_routes::rebuild_index),
        )
        .route(
            "/assets",
            get(data_routes::assets).post(data_routes::save_asset),
        )
        .route("/assets/skill-drafts", get(skill_draft_routes::list))
        .route("/assets/{id}", get(data_routes::asset))
        .route(
            "/assets/skill-drafts/{draft_id}",
            get(skill_draft_routes::read),
        )
        .route("/assets/{id}/{action}", post(data_routes::asset_action))
        .route("/assets/{id}/publish", post(data_routes::publish_skill))
        .route(
            "/assets/{id}/suggestions",
            get(data_routes::skill_suggestions).post(data_routes::suggest_skill),
        )
        .route(
            "/assets/{id}/suggestions/{suggestion_id}/review",
            post(data_routes::review_skill_suggestion),
        )
        .route(
            "/conversations/{id}/skill-selections",
            post(data_routes::select_skill)
                .get(data_routes::skill_selections)
                .delete(data_routes::remove_skill),
        )
        .route("/conversations/{id}/queries", get(data_routes::queries))
        .route("/queries", get(data_routes::query_history))
        .route("/queries/{id}", get(data_routes::query))
        .route("/queries/{id}/confirm", post(data_routes::confirm))
        .route("/queries/{id}/cancel", post(data_routes::cancel))
        .route("/queries/{id}/results", get(data_routes::results))
        .route("/queries/{id}/export.csv", get(query_export::export))
        .route("/semantic-access", get(semantic_routes::access))
        .route("/semantic-members", get(semantic_routes::members))
        .route("/knowledge/{id}/maintainer", post(semantic_routes::assign))
        .route(
            "/semantic-corrections",
            get(semantic_routes::list).post(semantic_routes::submit),
        )
        .route(
            "/semantic-corrections/{id}",
            get(semantic_routes::read).patch(semantic_routes::revise),
        )
        .route(
            "/semantic-corrections/{id}/review",
            post(semantic_routes::review),
        )
        .route(
            "/semantic-corrections/{id}/apply",
            post(semantic_routes::apply),
        )
        .route(
            "/knowledge-proposals",
            get(data_routes::proposals).post(semantic_routes::draft),
        )
        .route(
            "/knowledge-proposals/{id}/apply",
            post(data_routes::apply_proposal),
        )
        .route("/internal/data/tool-calls", post(data_routes::register))
        .route("/internal/data/tools", post(data_routes::tool))
        .route(
            "/internal/data/tool-rejections",
            post(data_routes::tool_rejection),
        )
        .layer(axum::extract::DefaultBodyLimit::max(512 * 1024))
        .with_state(state);
    let port = env::var("DATA_AGENT_API_PORT")?.parse::<u16>()?;
    let host = match env::var("DATA_AGENT_BIND_HOST") {
        Ok(host) => host.parse::<std::net::IpAddr>()?,
        Err(env::VarError::NotPresent) => std::net::Ipv4Addr::LOCALHOST.into(),
        Err(error) => return Err(error.into()),
    };
    let listener = tokio::net::TcpListener::bind((host, port)).await?;
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    eprintln!("api_started host={host} port={port}");
    axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            tokio::select! {
                result = tokio::signal::ctrl_c() => {
                    if let Err(error) = result {
                        eprintln!("api_signal_error {error}");
                    }
                }
                _ = terminate.recv() => {}
            }
            live.shutdown();
        })
        .await?;
    Ok(())
}
