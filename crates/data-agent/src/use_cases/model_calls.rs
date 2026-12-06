use crate::{
    contracts::generated::{FinalizeModelCall, ReserveModelCall, SendModelCall},
    modules::{access, conversations, runtime},
    persistence::AppTx,
    types::{AccessContext, Error, Result, epoch},
};
use serde_json::{Value, json};
use sqlx::MySqlPool;

pub async fn release_abandoned_reservations(pool: &MySqlPool) -> Result<bool> {
    let active = conversations::active_run_leases(pool).await?;
    runtime::release_abandoned_reservations(pool, &active).await
}

pub async fn reserve(
    pool: &MySqlPool,
    context: &AccessContext,
    input: ReserveModelCall,
) -> Result<Value> {
    let cid = runtime::locate_run(pool, &input.run_id).await?;
    reserve_with_cid(pool, context, &cid, input).await
}

pub async fn reserve_with_cid(
    pool: &MySqlPool,
    context: &AccessContext,
    cid: &str,
    input: ReserveModelCall,
) -> Result<Value> {
    let (mut tx, run) =
        lock_for_model_with_cid(pool, context, cid, &input.run_id, &input.lease_epoch, false)
            .await?;
    let receipt =
        runtime::reserve_model_call_checked_in_tx(&mut tx, &run, &context.space_id, &input).await?;
    tx.commit().await?;
    Ok(receipt)
}

pub async fn send(
    pool: &MySqlPool,
    context: &AccessContext,
    input: SendModelCall,
) -> Result<Value> {
    let cid = runtime::locate_run(pool, &input.run_id).await?;
    send_with_cid(pool, context, &cid, input).await
}

pub async fn send_with_cid(
    pool: &MySqlPool,
    context: &AccessContext,
    cid: &str,
    input: SendModelCall,
) -> Result<Value> {
    let (mut tx, run) =
        lock_for_model_with_cid(pool, context, cid, &input.run_id, &input.lease_epoch, true)
            .await?;
    let receipt =
        runtime::send_model_call_checked_in_tx(&mut tx, &run, &context.space_id, &input).await?;
    tx.commit().await?;
    Ok(receipt)
}

pub async fn mock_attempt(
    pool: &MySqlPool,
    context: &AccessContext,
    run_id: &str,
    lease: &str,
    attempt: &str,
    settle: bool,
) -> Result<Value> {
    let cid = runtime::locate_run(pool, run_id).await?;
    mock_attempt_with_cid(pool, context, &cid, run_id, lease, attempt, settle).await
}

pub async fn mock_attempt_with_cid(
    pool: &MySqlPool,
    context: &AccessContext,
    cid: &str,
    run_id: &str,
    lease: &str,
    attempt: &str,
    settle: bool,
) -> Result<Value> {
    let (mut tx, run) = lock_for_model_with_cid(pool, context, cid, run_id, lease, !settle).await?;
    if settle {
        runtime::settle_model_call_in_tx(&mut tx, &run, attempt).await?;
    } else {
        access::authorize_model("local_mock")?;
        runtime::issue_model_call_in_tx(&mut tx, &run, attempt).await?;
    }
    tx.commit().await?;
    Ok(json!({"state":if settle {"settled"}else{"issued"}}))
}

async fn lock_for_model_with_cid<'a>(
    pool: &'a MySqlPool,
    context: &AccessContext,
    cid: &str,
    id: &str,
    lease: &str,
    sending: bool,
) -> Result<(AppTx<'a>, runtime::LockedRun)> {
    let mut tx = AppTx::begin(pool).await?;
    let lease = epoch(lease)?;
    let mut run = lock_running(&mut tx, context, cid, id, lease).await?;
    if sending {
        let authority = super::personal_assets::read_skill_authority_with_snapshot_in_tx(
            &mut tx,
            context,
            cid,
            &run.recovery_chain_id,
            run.authority_snapshot.as_ref(),
        )
        .await?;
        if super::context_authority::has_sources(&authority) {
            // 平台实时权限在锁外取得，发送前重锁原租约并核对实际精读版本。
            tx.commit().await?;
            let catalog = super::knowledge::catalog_context(context).await?;
            let mut checked = super::context_authority::CheckedTextResults::default();
            checked
                .include(pool, &catalog, std::slice::from_ref(&authority), false)
                .await?;
            tx = AppTx::begin(pool).await?;
            run = lock_running(&mut tx, &catalog, cid, id, lease).await?;
            super::personal_assets::assert_read_skill_authority_in_tx(
                &mut tx, &catalog, &authority, &checked,
            )
            .await?;
        }
    }
    Ok((tx, run))
}

async fn lock_running(
    tx: &mut AppTx<'_>,
    context: &AccessContext,
    cid: &str,
    id: &str,
    lease: u64,
) -> Result<runtime::LockedRun> {
    let conversation = conversations::lock_conversation_in_tx(tx, context, cid).await?;
    conversations::assert_turn_in_tx(tx, &conversation, id, lease)?;
    let run = runtime::lock_run_in_tx(tx, id, cid).await?;
    if run.state != "running" {
        return Err(Error::new("lease_lost"));
    }
    Ok(run)
}

pub async fn finalize(
    pool: &MySqlPool,
    context: &AccessContext,
    input: FinalizeModelCall,
) -> Result<Value> {
    let cid = runtime::locate_run(pool, &input.run_id).await?;
    finalize_with_cid(pool, context, &cid, input).await
}

pub async fn finalize_with_cid(
    pool: &MySqlPool,
    context: &AccessContext,
    cid: &str,
    input: FinalizeModelCall,
) -> Result<Value> {
    let mut tx = AppTx::begin(pool).await?;
    // 删除/取消后只结算原调用；收尾锁仍核对归属，不授予发送或业务写权限。
    let _conversation = conversations::lock_for_cleanup_in_tx(&mut tx, context, cid).await?;
    let run = runtime::lock_run_in_tx(&mut tx, &input.run_id, cid).await?;
    if run.lease_epoch != epoch(&input.lease_epoch)? {
        return Err(Error::new("lease_lost"));
    }
    let receipt = runtime::finalize_model_call_in_tx(&mut tx, &run, &input).await?;
    tx.commit().await?;
    Ok(receipt)
}
