use crate::{
    State,
    routes::{bearer, failure, session_cookie},
};
use axum::{
    Json,
    extract::{Path, Query, State as AxumState},
    http::{HeaderMap, StatusCode},
    response::sse::{Event, KeepAlive, KeepAliveStream, Sse},
};
use data_agent::{
    live_changes::{self, Change, ConversationScope, Publisher},
    modules::{access, conversations},
    types::{AccessContext, Error, Result, epoch, id},
    use_cases::{query_workflow, read_conversation},
};
use serde_json::{Value, json};
use sqlx::MySqlPool;
use std::{
    collections::{HashMap, HashSet},
    convert::Infallible,
    future::pending,
    sync::{Arc, Mutex as SyncMutex, RwLock as SyncRwLock, Weak},
    time::Duration,
};
use tokio::{
    sync::{Semaphore, broadcast, mpsc, watch},
    time::Instant,
};
use tokio_stream::wrappers::ReceiverStream;

#[derive(Clone, PartialEq, Eq, Hash)]
enum Topic {
    Conversation(String),
    Space(String),
    Session(String),
}

#[derive(Clone)]
enum Frame {
    Timeline {
        sequence: u64,
        json: Arc<str>,
    },
    State {
        read_started: Instant,
        json: Arc<str>,
    },
    Catalog,
    Corrections,
    Authority,
    Closed(&'static str),
    Lagged,
}

struct Subscription {
    _channel: Arc<broadcast::Sender<Frame>>,
    receiver: broadcast::Receiver<Frame>,
}
impl Subscription {
    async fn recv(&mut self) -> std::result::Result<Frame, broadcast::error::RecvError> {
        self.receiver.recv().await
    }
}

#[derive(Default)]
struct ConversationChanges {
    context: Option<ConversationScope>,
    events: Vec<Value>,
    runs: bool,
    tasks: bool,
    queries: bool,
}

#[derive(Clone)]
pub struct LiveEvents {
    topics: Arc<SyncRwLock<HashMap<Topic, Weak<broadcast::Sender<Frame>>>>>,
    publisher: Publisher,
    projections: Arc<SyncMutex<HashMap<String, Option<ConversationChanges>>>>,
    projection_slots: Arc<Semaphore>,
    shutdown: watch::Sender<bool>,
}

impl LiveEvents {
    pub fn start(pool: &MySqlPool) -> Result<Self> {
        let (publisher, mut incoming) = Publisher::channel();
        live_changes::install(publisher.clone())?;
        let live = Self {
            topics: Arc::default(),
            publisher,
            projections: Arc::default(),
            projection_slots: Arc::new(Semaphore::new(16)),
            shutdown: watch::channel(false).0,
        };
        let publisher = live.clone();
        let pool = pool.clone();
        tokio::spawn(async move {
            while let Some(changes) = incoming.recv().await {
                publisher.publish(&pool, changes).await;
            }
        });
        Ok(live)
    }

    pub fn shutdown(&self) {
        self.shutdown.send_replace(true);
    }

    fn listen(&self, topic: Topic) -> Subscription {
        let mut topics = self
            .topics
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        topics.retain(|_, channel| channel.strong_count() > 0);
        let channel = topics
            .get(&topic)
            .and_then(Weak::upgrade)
            .unwrap_or_else(|| {
                let channel = Arc::new(broadcast::channel(256).0);
                topics.insert(topic, Arc::downgrade(&channel));
                channel
            });
        Subscription {
            receiver: channel.subscribe(),
            _channel: channel,
        }
    }

    fn channel(&self, topic: &Topic) -> Option<Arc<broadcast::Sender<Frame>>> {
        self.topics
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(topic)
            .and_then(Weak::upgrade)
    }

    fn broadcast(&self, topic: Topic, frame: Frame) {
        if let Some(channel) = self.channel(&topic) {
            // 最后一位订阅者刚退出时，该帧留给下次重连的历史重放。
            drop(channel.send(frame));
        }
    }

    async fn publish(&self, pool: &MySqlPool, changes: Vec<Change>) {
        let mut conversations = HashMap::<String, ConversationChanges>::new();
        let mut catalog = HashSet::new();
        for change in changes {
            match change {
                Change::Resync => self.publisher.invalidate(),
                Change::Timeline { scope, event } => {
                    let update = conversations
                        .entry(scope.conversation_id.clone())
                        .or_default();
                    match event["type"].as_str() {
                        Some("assistant_delta") => {}
                        Some("tool_result") => update.runs = true,
                        Some(
                            "analysis_report_saved" | "analysis_evidence_saved" | "task_cancelled",
                        ) => {
                            update.tasks = true;
                            update.runs = true;
                        }
                        _ => {
                            update.tasks = true;
                            update.runs = true;
                            update.queries = true;
                        }
                    }
                    update.context = Some(scope);
                    update.events.push(event);
                }
                Change::Run { scope } => {
                    let update = conversations
                        .entry(scope.conversation_id.clone())
                        .or_default();
                    update.context = Some(scope);
                    update.runs = true;
                }
                Change::Activity { conversation_id } => {
                    conversations.entry(conversation_id).or_default().runs = true;
                }
                Change::Query { conversation_id } => {
                    conversations.entry(conversation_id).or_default().queries = true;
                }
                Change::ConversationDeleted { conversation_id } => {
                    self.broadcast(
                        Topic::Conversation(conversation_id),
                        Frame::Closed("not_available"),
                    );
                }
                Change::Catalog { space_id } => {
                    catalog.insert(space_id);
                }
                Change::Corrections { space_id } => {
                    self.broadcast(Topic::Space(space_id), Frame::Corrections);
                }
                Change::Authority { space_id } => {
                    self.broadcast(Topic::Space(space_id), Frame::Authority);
                }
                Change::SessionRevoked { session_hash } => {
                    self.broadcast(
                        Topic::Session(session_hash),
                        Frame::Closed("unauthenticated"),
                    );
                }
            }
        }
        for space_id in catalog {
            self.broadcast(Topic::Space(space_id), Frame::Catalog);
        }
        for (cid, mut update) in conversations {
            let Some(channel) = self.channel(&Topic::Conversation(cid.clone())) else {
                continue;
            };
            for event in std::mem::take(&mut update.events) {
                match event["event_seq"]
                    .as_str()
                    .and_then(|value| epoch(value).ok())
                {
                    Some(sequence) => drop(channel.send(Frame::Timeline {
                        sequence,
                        json: event.to_string().into(),
                    })),
                    None => drop(channel.send(Frame::Lagged)),
                }
            }
            if update.runs || update.tasks || update.queries {
                self.schedule_projection(pool, cid, channel, update);
            }
        }
    }

    fn schedule_projection(
        &self,
        pool: &MySqlPool,
        cid: String,
        channel: Arc<broadcast::Sender<Frame>>,
        update: ConversationChanges,
    ) {
        use std::collections::hash_map::Entry;
        {
            let mut projections = self
                .projections
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match projections.entry(cid.clone()) {
                Entry::Occupied(mut slot) => {
                    if let Some(pending) = slot.get_mut() {
                        pending.runs |= update.runs;
                        pending.tasks |= update.tasks;
                        pending.queries |= update.queries;
                        if update.context.is_some() {
                            pending.context = update.context;
                        }
                    } else {
                        slot.insert(Some(update));
                    }
                    return;
                }
                Entry::Vacant(slot) => {
                    slot.insert(Some(update));
                }
            }
        }
        let live = self.clone();
        let pool = pool.clone();
        tokio::spawn(async move {
            loop {
                let update = {
                    let mut projections = live
                        .projections
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    match projections.get_mut(&cid).and_then(Option::take) {
                        Some(update) => update,
                        None => {
                            projections.remove(&cid);
                            return;
                        }
                    }
                };
                if channel.receiver_count() == 0 {
                    continue;
                }
                if let Err(error) =
                    deliver_state(&pool, &live.projection_slots, &channel, &cid, update).await
                {
                    eprintln!("live_event_projection_failed code={}", error.code);
                    drop(channel.send(Frame::Lagged));
                }
            }
        });
    }
}

async fn deliver_state(
    pool: &MySqlPool,
    slots: &Semaphore,
    channel: &broadcast::Sender<Frame>,
    cid: &str,
    update: ConversationChanges,
) -> Result<()> {
    let context = if let Some(scope) = update.context {
        AccessContext {
            user_id: scope.user_id,
            space_id: scope.space_id,
            request_id: id(),
            table_access: None,
        }
    } else {
        let scope = conversations::locate_conversation(pool, cid).await?;
        AccessContext {
            user_id: scope.owner_id,
            space_id: scope.space_id,
            request_id: id(),
            table_access: None,
        }
    };
    let read_started = Instant::now();
    // 平台目录权核验必须在投影槽外完成，避免慢平台阻塞其他独立会话的本地状态投影。
    let context = data_agent::use_cases::knowledge::catalog_context(&context).await?;
    let state = overview(
        pool,
        &context,
        cid,
        slots,
        update.runs || update.tasks,
        update.tasks,
        update.queries,
    )
    .await?;
    drop(channel.send(Frame::State {
        read_started,
        json: state.to_string().into(),
    }));
    Ok(())
}

async fn overview(
    pool: &MySqlPool,
    context: &AccessContext,
    cid: &str,
    slots: &Semaphore,
    runs: bool,
    tasks: bool,
    queries: bool,
) -> Result<Value> {
    let run_fut = async {
        if runs {
            // 投影槽只覆盖本地任务和运行读取，平台权限、结果查证沿各自请求期限。
            let _permit = slots
                .acquire()
                .await
                .map_err(|_| Error::new("unavailable"))?;
            read_conversation::live_states(pool, context, cid, tasks).await
        } else {
            Ok(json!({}))
        }
    };
    let query_fut = async {
        if queries {
            Ok(Some(
                serde_json::to_value(query_workflow::list(pool, context, cid).await?)
                    .map_err(|_| Error::new("unavailable"))?,
            ))
        } else {
            Ok(None)
        }
    };
    let (mut result, query_list) = tokio::try_join!(run_fut, query_fut)?;
    if let Some(query_list) = query_list {
        result["query_list"] = query_list;
    }
    Ok(result)
}

pub async fn receive(
    AxumState(state): AxumState<State>,
    headers: HeaderMap,
    Json(changes): Json<Vec<Change>>,
) -> std::result::Result<StatusCode, (StatusCode, Json<Value>)> {
    if bearer(&headers) != Some(state.internal_token.as_str()) {
        return Err(failure(Error::new("unauthenticated")));
    }
    state.live.publisher.enqueue(changes).map_err(failure)?;
    Ok(StatusCode::NO_CONTENT)
}

type OutboundEvent = std::result::Result<Event, Infallible>;
type Stream = Sse<KeepAliveStream<ReceiverStream<OutboundEvent>>>;
type HttpStream = std::result::Result<Stream, (StatusCode, Json<Value>)>;

pub async fn conversation(
    AxumState(state): AxumState<State>,
    headers: HeaderMap,
    Path(cid): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> HttpStream {
    let after = query
        .get("after_seq")
        .map(|value| value.parse::<u64>())
        .transpose()
        .map_err(|_| failure(Error::new("invalid_input")))?;
    let last = headers
        .get("Last-Event-ID")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    listen(
        state,
        headers,
        Some((cid, after.max(last).unwrap_or(0))),
        query.get("view").is_some_and(|v| v == "workbench"),
    )
    .await
}

pub async fn workspace(AxumState(state): AxumState<State>, headers: HeaderMap) -> HttpStream {
    listen(state, headers, None, false).await
}

async fn stream_identity(
    state: &State,
    headers: &HeaderMap,
) -> Result<(AccessContext, Option<(Subscription, Instant)>)> {
    if let Some(token) = bearer(headers) {
        return Ok((state.identities.resolve(token)?, None));
    }
    let hash =
        access::session_token_hash(session_cookie(headers).ok_or(Error::new("unauthenticated"))?);
    let revocation = state.live.listen(Topic::Session(hash.clone()));
    let before_lookup = Instant::now();
    let session = access::resolve_session(&state.pool, &hash)
        .await?
        .ok_or(Error::new("unauthenticated"))?;
    let context = AccessContext {
        user_id: session.user_id,
        space_id: session.space_id,
        request_id: id(),
        table_access: None,
    };
    Ok((
        context,
        Some((
            revocation,
            before_lookup + Duration::from_millis(session.remaining_ms),
        )),
    ))
}

async fn listen(
    state: State,
    headers: HeaderMap,
    conversation: Option<(String, u64)>,
    workbench: bool,
) -> HttpStream {
    let mut missed = state.live.publisher.subscribe_missed();
    let mut shutdown = state.live.shutdown.subscribe();
    if *shutdown.borrow() {
        return Err(failure(Error::new("unavailable")));
    }
    let (context, session) = stream_identity(&state, &headers).await.map_err(failure)?;
    let mut space = state.live.listen(Topic::Space(context.space_id.clone()));
    // 工作台首连只需查一次目录权限，供首屏事件重放与初始状态概览共用（不跨连接缓存）。
    let (context, has_catalog) = if workbench && conversation.is_some() {
        (
            data_agent::use_cases::knowledge::catalog_context(&context)
                .await
                .map_err(failure)?,
            true,
        )
    } else {
        (context, false)
    };
    // 先订阅再补历史，提交落在两步之间也可按序号去重。
    let tail = if let Some((cid, after)) = conversation {
        let connection = state.live.listen(Topic::Conversation(cid.clone()));
        let first = read_conversation::read_events_with_context(
            &state.pool,
            &context,
            &cid,
            after,
            has_catalog,
        )
        .await
        .map_err(failure)?;
        Some((connection, cid, after, first))
    } else {
        None
    };
    let (send, receive) = mpsc::channel(128);
    tokio::spawn(async move {
        let revoked = async {
            if let Some((mut revoke, expires)) = session {
                tokio::select! {
                    _ = revoke.recv() => {}
                    _ = tokio::time::sleep_until(expires) => {}
                }
            } else {
                pending::<()>().await;
            }
        };
        let forward = async {
            let mut cursor = 0;
            let mut live = None;
            let mut initial_state_read = Instant::now();
            if let Some((connection, cid, after, first)) = tail {
                cursor = after;
                replay(
                    &state.pool,
                    &context,
                    &cid,
                    has_catalog,
                    &send,
                    &mut cursor,
                    first,
                )
                .await?;
                if workbench {
                    initial_state_read = Instant::now();
                    let initial = overview(
                        &state.pool,
                        &context,
                        &cid,
                        &state.live.projection_slots,
                        true,
                        true,
                        true,
                    )
                    .await?;
                    send_frame(
                        &send,
                        Event::default()
                            .event("workbench_state")
                            .id(cursor.to_string())
                            .data(initial.to_string()),
                    )
                    .await?;
                }
                live = Some(connection);
            }
            loop {
                let received = tokio::select! {
                    biased;
                    result = space.recv() => match result {
                        Err(broadcast::error::RecvError::Lagged(_)) => return Ok(Some(lagged_frame(true))),
                        result => result,
                    },
                    result = receive_frame(&mut live) => result,
                };
                let event = match received {
                    Ok(Frame::Timeline { sequence, json }) => {
                        if sequence <= cursor {
                            continue;
                        }
                        if sequence != cursor + 1 {
                            return Ok(Some(lagged_frame(false)));
                        }
                        cursor = sequence;
                        Event::default()
                            .id(sequence.to_string())
                            .data(json.as_ref())
                    }
                    Ok(Frame::State { read_started, json })
                        if workbench && read_started >= initial_state_read =>
                    {
                        Event::default()
                            .event("workbench_state")
                            .data(json.as_ref())
                    }
                    Ok(Frame::State { .. }) => continue,
                    Ok(Frame::Catalog) => Event::default().event("catalog_changed").data("{}"),
                    Ok(Frame::Corrections) => {
                        Event::default().event("corrections_changed").data("{}")
                    }
                    Ok(Frame::Authority) if workbench => return Ok(Some(lagged_frame(true))),
                    Ok(Frame::Authority) => Event::default().event("authority_changed").data("{}"),
                    Ok(Frame::Closed(code)) => return Ok(Some(closed_frame(code))),
                    Ok(Frame::Lagged) | Err(broadcast::error::RecvError::Lagged(_)) => {
                        return Ok(Some(lagged_frame(false)));
                    }
                    Err(broadcast::error::RecvError::Closed) => return Ok::<_, Error>(None),
                };
                send_frame(&send, event).await?;
            }
        };
        let terminal = tokio::select! {
            biased;
            _ = send.closed() => return,
            _ = shutdown.changed() => return,
            _ = revoked => Some(closed_frame("unauthenticated")),
            _ = missed.changed() => Some(lagged_frame(true)),
            result = forward => match result {
                Ok(terminal) => terminal,
                Err(error) => {
                    if error.code != "closed" {
                        eprintln!("live_replay_failed code={}", error.code);
                    }
                    None
                }
            }
        };
        if let Some(event) = terminal {
            // 慢客户端接不下最后一帧时关闭流，重连仍从持久序号核对权限和补读。
            drop(send.try_send(Ok(event)));
        }
    });
    Ok(Sse::new(ReceiverStream::new(receive)).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keep-alive"),
    ))
}

async fn receive_frame(
    live: &mut Option<Subscription>,
) -> std::result::Result<Frame, broadcast::error::RecvError> {
    match live {
        Some(live) => live.recv().await,
        None => pending().await,
    }
}

async fn replay(
    pool: &MySqlPool,
    context: &AccessContext,
    cid: &str,
    has_catalog: bool,
    send: &mpsc::Sender<OutboundEvent>,
    cursor: &mut u64,
    mut page: Vec<Value>,
) -> Result<()> {
    loop {
        let len = page.len();
        for event in page {
            *cursor = epoch(
                event["event_seq"]
                    .as_str()
                    .ok_or(Error::new("invalid_input"))?,
            )?;
            send_frame(
                send,
                Event::default()
                    .id(cursor.to_string())
                    .data(event.to_string()),
            )
            .await?;
        }
        if len < 1000 {
            return Ok(());
        }
        page =
            read_conversation::read_events_with_context(pool, context, cid, *cursor, has_catalog)
                .await?;
    }
}

async fn send_frame(send: &mpsc::Sender<OutboundEvent>, event: Event) -> Result<()> {
    match tokio::time::timeout(Duration::from_secs(2), send.send(Ok(event))).await {
        Ok(Ok(())) => Ok(()),
        _ => Err(Error::new("closed")),
    }
}

fn closed_frame(code: &'static str) -> Event {
    Event::default()
        .event("stream_closed")
        .data(json!({"code":code}).to_string())
}

fn lagged_frame(recheck_authority: bool) -> Event {
    let reason = if recheck_authority {
        r#"{"reason":"authority_changed"}"#
    } else {
        "{}"
    };
    Event::default().event("lagged").data(reason)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_client_that_stops_reading_releases_the_forwarder() {
        let (send, _stalled_client) = mpsc::channel(1);
        send_frame(&send, Event::default().data("first"))
            .await
            .unwrap();
        let result = tokio::time::timeout(
            Duration::from_secs(4),
            send_frame(&send, Event::default().data("second")),
        )
        .await
        .expect("慢客户端不能无限阻塞转发");
        assert_eq!(result.unwrap_err().code, "closed");
    }
}
