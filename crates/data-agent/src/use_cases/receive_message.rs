use crate::{
    contracts::generated::{CreateConversation, MessageInput},
    modules::{conversations, jobs, runtime},
    persistence::AppTx,
    types::{AccessContext, Result, fingerprint, id},
};
use serde_json::{Value, json};
use sqlx::MySqlPool;

pub async fn create_conversation(
    pool: &MySqlPool,
    context: &AccessContext,
    input: CreateConversation,
) -> Result<Value> {
    let mut tx = AppTx::begin(pool).await?;
    let cid =
        conversations::create_conversation_in_tx(&mut tx, context, &input.operation_id).await?;
    tx.commit().await?;
    Ok(json!({"conversation_id":cid}))
}
pub async fn receive_message(
    pool: &MySqlPool,
    context: &AccessContext,
    cid: &str,
    input: MessageInput,
    profile: Option<&crate::contracts::generated::ModelProfile>,
) -> Result<Value> {
    let mut payload = json!({"text":input.text});
    if let Some(selection) = &input.model_selection {
        payload["model_selection"] = serde_json::to_value(selection)
            .map_err(|_| crate::types::Error::new("invalid_input"))?;
    }
    let fp = fingerprint(&payload);
    let mut initialized = false;
    loop {
        let mut tx = AppTx::begin(pool).await?;
        let locked = conversations::lock_conversation_in_tx(&mut tx, context, cid).await?;
        if let Some(message) =
            conversations::find_message_in_tx(&mut tx, context, cid, &input.client_message_id, &fp)
                .await?
        {
            tx.commit().await?;
            return Ok(json!({"message_id":message.id,"request_id":message.request_id}));
        }
        let selection = input
            .model_selection
            .as_ref()
            .or(locked.model_selection.as_ref());
        let Some((effective_profile, initial)) = runtime::model_configuration::try_selection_in_tx(
            &mut tx,
            &context.space_id,
            profile,
            selection,
        )
        .await?
        else {
            drop(tx);
            if initialized {
                return Err(crate::types::Error::new("not_available"));
            }
            super::model_configuration::initialize(pool, context, profile).await?;
            initialized = true;
            continue;
        };
        if locked.model_selection.is_none()
            && let Some(initial) = initial
        {
            conversations::save_model_selection_in_tx(
                &mut tx,
                &locked,
                locked.model_selection_version,
                &initial,
            )
            .await?;
        }
        let message = conversations::accept_message_in_tx(
            &mut tx,
            &locked,
            &input.client_message_id,
            &input.text,
            &fp,
            &context.request_id,
        )
        .await?;
        conversations::append_event_in_tx(
            &mut tx,
            &locked,
            &id(),
            "message",
            json!({"message_id":message.id,"text":input.text,"request_clock":message.request_clock}),
        )
        .await?;
        if let Some(effective) = effective_profile.as_ref()
            && profile.is_none_or(|base| base.trial_id != effective.trial_id)
        {
            // 受管模型入队前同事务补齐对应 trial，避免 worker 抢先预留时找不到行，也避免每次消息额外开事务。
            runtime::ensure_default_trial_in_tx(&mut tx, effective).await?;
        }
        runtime::open_budget_scope_in_tx(
            &mut tx,
            &message.budget_scope_id,
            &message.id,
            effective_profile.as_ref(),
        )
        .await?;
        jobs::enqueue_in_tx(&mut tx, cid, &message.id).await?;
        tx.commit().await?;
        eprintln!(
            "message_saved request={} message={} conversation={}",
            message.request_id, message.id, cid
        );
        return Ok(json!({"message_id":message.id,"request_id":message.request_id}));
    }
}
