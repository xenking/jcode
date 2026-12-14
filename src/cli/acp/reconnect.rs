use crate::protocol::{Request, ServerEvent};
use crate::transport::{ReadHalf, WriteHalf};
use anyhow::{Context, Result};
use serde_json::Value;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::sync::{Mutex, mpsc, oneshot};

pub(super) const RECONNECT_TIMEOUT: Duration = Duration::from_secs(120);
const INITIAL_BACKOFF: Duration = Duration::from_millis(100);
const MAX_BACKOFF: Duration = Duration::from_secs(5);

pub(super) enum DaemonTransport {
    Direct(DaemonSocket),
    Managed(ManagedConnection),
}

pub(super) struct DaemonSocket {
    reader: Mutex<Lines<BufReader<ReadHalf>>>,
    writer: Mutex<WriteHalf>,
}

impl DaemonSocket {
    pub(super) fn new(reader: ReadHalf, writer: WriteHalf) -> Self {
        Self {
            reader: Mutex::new(BufReader::new(reader).lines()),
            writer: Mutex::new(writer),
        }
    }

    pub(super) async fn send(&self, request: &Request) -> Result<()> {
        let mut json = serde_json::to_string(request)?;
        json.push('\n');
        let mut writer = self.writer.lock().await;
        writer.write_all(json.as_bytes()).await?;
        writer.flush().await?;
        Ok(())
    }

    pub(super) async fn read_event(&self) -> Result<ServerEvent> {
        let line = self
            .reader
            .lock()
            .await
            .next_line()
            .await?
            .context("Jcode daemon disconnected")?;
        let event = serde_json::from_str(&line)
            .with_context(|| format!("failed to decode Jcode daemon event: {}", line.trim_end()))?;
        Ok(crate::cli::commands::unwrap_turn_event(event))
    }
}

pub(super) struct ManagedConnection {
    requests: mpsc::Sender<DaemonRequest>,
    events: Mutex<mpsc::Receiver<Result<ServerEvent>>>,
    idle_events: Option<mpsc::Receiver<IdleEvent>>,
    task: tokio::task::JoinHandle<()>,
}

pub(super) enum IdleEvent {
    Daemon(Box<ServerEvent>),
    Reattached(Vec<Value>),
}

struct DaemonRequest {
    request: Request,
    sent: oneshot::Sender<Result<()>>,
}

enum ConnectionState {
    Connected(Box<DaemonSocket>),
    Reconnecting { cause: String },
    Failed { cause: String },
}

impl Drop for ManagedConnection {
    fn drop(&mut self) {
        self.close();
    }
}

impl ManagedConnection {
    pub(super) fn new<F, Fut>(
        socket: DaemonSocket,
        model: Arc<Mutex<Option<String>>>,
        timeout: Duration,
        restore: F,
    ) -> Self
    where
        F: Fn(Option<String>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(DaemonSocket, Vec<Value>)>> + Send + 'static,
    {
        let (requests, incoming) = mpsc::channel(16);
        let (events, outgoing) = mpsc::channel(64);
        let (idle_events, idle_incoming) = mpsc::channel(64);
        Self {
            requests,
            events: Mutex::new(outgoing),
            idle_events: Some(idle_incoming),
            task: tokio::spawn(maintain(
                socket,
                model,
                timeout,
                restore,
                incoming,
                events,
                idle_events,
            )),
        }
    }

    pub(super) fn take_idle_events(&mut self) -> Option<mpsc::Receiver<IdleEvent>> {
        self.idle_events.take()
    }

    pub(super) fn close(&self) {
        self.task.abort();
    }

    pub(super) async fn send(&self, request: &Request) -> Result<()> {
        let (sent, result) = oneshot::channel();
        self.requests
            .send(DaemonRequest {
                request: request.clone(),
                sent,
            })
            .await
            .map_err(|_| anyhow::anyhow!("Jcode daemon connection manager stopped"))?;
        result
            .await
            .context("Jcode daemon connection manager stopped")?
    }

    pub(super) async fn read_event(&self) -> Result<ServerEvent> {
        self.events
            .lock()
            .await
            .recv()
            .await
            .ok_or_else(|| anyhow::anyhow!("Jcode daemon connection manager stopped"))?
    }
}

async fn maintain<F, Fut>(
    socket: DaemonSocket,
    selected_model: Arc<Mutex<Option<String>>>,
    timeout: Duration,
    restore: F,
    mut requests: mpsc::Receiver<DaemonRequest>,
    events: mpsc::Sender<Result<ServerEvent>>,
    idle_events: mpsc::Sender<IdleEvent>,
) where
    F: Fn(Option<String>) -> Fut + Send + Sync,
    Fut: Future<Output = Result<(DaemonSocket, Vec<Value>)>> + Send,
{
    let mut state = ConnectionState::Connected(Box::new(socket));
    let mut pending = None;
    let mut retry_request = None;
    let mut reload_id = None;
    loop {
        match state {
            ConnectionState::Connected(ref session) => {
                tokio::select! {
                    request = async {
                        match retry_request.take() {
                            Some(request) => Some(request),
                            None => requests.recv().await,
                        }
                    } => {
                        let Some(request) = request else { return };
                        match session.send(&request.request).await {
                            Ok(()) => {
                                if !matches!(request.request, Request::Cancel { .. }) {
                                    pending = Some(request.request);
                                }
                                if request.sent.send(Ok(())).is_err() {
                                    crate::logging::info("ACP request acknowledgement receiver was dropped");
                                }
                            }
                            Err(error) => {
                                let cause = format!("Jcode daemon disconnected while sending request: {error:#}");
                                if request.sent.send(Err(anyhow::anyhow!(cause.clone()))).is_err() {
                                    crate::logging::warn(&format!("ACP request error receiver was dropped: {cause}"));
                                }
                                if pending.take().is_some()
                                    && events.send(Err(anyhow::anyhow!(cause.clone()))).await.is_err() {
                                    return;
                                }
                                state = ConnectionState::Reconnecting { cause };
                            }
                        }
                    }
                    event = session.read_event() => {
                        match event {
                            Ok(event) => {
                                if let ServerEvent::Reloading { reload_id: id, .. } = &event {
                                    reload_id = id.clone();
                                }
                                if let Some(request) = &pending {
                                    let complete = completes_request(request, &event);
                                    if complete
                                        && let Request::SetModel { model, .. } = request
                                        && matches!(&event, ServerEvent::ModelChanged { error: None, .. }) {
                                        *selected_model.lock().await = Some(model.clone());
                                    }
                                    if events.send(Ok(event)).await.is_err() { return; }
                                    if complete { pending = None; }
                                } else {
                                    // No request owns this event. The idle mapper is
                                    // optional, so keep reading if its client is gone.
                                    let _ = idle_events.send(IdleEvent::Daemon(Box::new(event))).await;
                                }
                            }
                            Err(error) => {
                                let cause = format!("Jcode daemon disconnected; interrupted request was not replayed: {error:#}");
                                if pending.take().is_some()
                                    && events.send(Err(anyhow::anyhow!(cause.clone()))).await.is_err() {
                                    return;
                                }
                                state = ConnectionState::Reconnecting { cause };
                            }
                        }
                    }
                }
            }
            ConnectionState::Reconnecting { ref cause } => {
                crate::logging::info(&format!("ACP reconnecting: {cause}"));
                let reconnect = reconnect_with_backoff(timeout, || restore(reload_id.clone()));
                match reconnect.await {
                    Ok((session, options)) => {
                        reload_id = None;
                        pending = None;
                        state = ConnectionState::Connected(Box::new(session));
                        if !options.is_empty() {
                            let _ = idle_events.send(IdleEvent::Reattached(options)).await;
                        }
                    }
                    Err(error) => {
                        let cause = format!(
                            "Failed to reconnect to Jcode daemon within {timeout:?}: {error:#}. Retry the ACP request to try again"
                        );
                        if let Some(request) = retry_request.take()
                            && request
                                .sent
                                .send(Err(anyhow::anyhow!(cause.clone())))
                                .is_err()
                        {
                            crate::logging::warn(&format!(
                                "ACP retry error receiver was dropped: {cause}"
                            ));
                        }
                        while let Ok(request) = requests.try_recv() {
                            if request
                                .sent
                                .send(Err(anyhow::anyhow!(cause.clone())))
                                .is_err()
                            {
                                crate::logging::warn(&format!(
                                    "ACP queued request error receiver was dropped: {cause}"
                                ));
                            }
                        }
                        reload_id = None;
                        state = ConnectionState::Failed { cause };
                    }
                }
            }
            ConnectionState::Failed { ref cause } => {
                let Some(request) = requests.recv().await else {
                    return;
                };
                retry_request = Some(request);
                state = ConnectionState::Reconnecting {
                    cause: cause.clone(),
                };
            }
        }
    }
}

fn completes_request(request: &Request, event: &ServerEvent) -> bool {
    let id = request.id();
    match event {
        ServerEvent::Done { id: event_id } | ServerEvent::Error { id: event_id, .. } => {
            *event_id == id
        }
        ServerEvent::History { id: event_id, .. } => {
            *event_id == id
                && matches!(
                    request,
                    Request::GetHistory { .. } | Request::GetModelCatalog { .. }
                )
        }
        ServerEvent::ModelChanged { id: event_id, .. } => {
            *event_id == id && matches!(request, Request::SetModel { .. })
        }
        ServerEvent::ReasoningEffortChanged { id: event_id, .. } => {
            *event_id == id && matches!(request, Request::SetReasoningEffort { .. })
        }
        ServerEvent::Reloading { .. } => true,
        _ => false,
    }
}

pub(super) async fn reconnect_with_backoff<T, F, Fut>(
    timeout: Duration,
    mut attempt: F,
) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let mut last_error = String::from("daemon unavailable");
    let result = tokio::time::timeout(timeout, async {
        let mut backoff = INITIAL_BACKOFF;
        loop {
            tokio::time::sleep(backoff).await;
            match attempt().await {
                Ok(connection) => return connection,
                Err(error) => last_error = format!("{error:#}"),
            }
            backoff = (backoff * 2).min(MAX_BACKOFF);
        }
    })
    .await;
    result.map_err(|_| anyhow::anyhow!(last_error))
}
