use super::Agent;
use crate::protocol::ServerEvent;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard};
use tokio::sync::mpsc;

type Apply = Box<dyn FnOnce(&mut Agent, &mpsc::UnboundedSender<ServerEvent>) + Send>;

struct Pending {
    generation: u64,
    request_id: u64,
    model: String,
    events: mpsc::UnboundedSender<ServerEvent>,
    apply: Apply,
}

static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);
static SWITCHES: LazyLock<Mutex<HashMap<String, Pending>>> = LazyLock::new(Mutex::default);

fn switches() -> MutexGuard<'static, HashMap<String, Pending>> {
    SWITCHES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn notify(events: &mpsc::UnboundedSender<ServerEvent>, event: ServerEvent) {
    if events.send(event).is_err() {
        crate::logging::debug("Model switch observer disconnected");
    }
}

fn cancelled(request_id: u64, entry: Option<&Pending>) -> ServerEvent {
    ServerEvent::ModelChangeCancelled {
        id: request_id,
        pending_id: entry.map(|entry| entry.request_id),
        model: entry.map(|entry| entry.model.clone()),
    }
}

pub(crate) fn enqueue(
    session_id: &str,
    request_id: u64,
    model: String,
    events: &mpsc::UnboundedSender<ServerEvent>,
    apply: impl FnOnce(&mut Agent, &mpsc::UnboundedSender<ServerEvent>) + Send + 'static,
) -> u64 {
    let generation = NEXT_GENERATION.fetch_add(1, Ordering::Relaxed);
    let mut pending = switches();
    if let Some(previous) = pending.insert(
        session_id.to_owned(),
        Pending {
            generation,
            request_id,
            model: model.clone(),
            events: events.clone(),
            apply: Box::new(apply),
        },
    ) {
        notify(&previous.events, cancelled(request_id, Some(&previous)));
    }
    notify(
        events,
        ServerEvent::ModelChangePending {
            id: request_id,
            model,
        },
    );
    drop(pending);
    publish(session_id);
    generation
}

pub(crate) fn supersede(session_id: &str, request_id: u64) {
    if let Some(previous) = switches().remove(session_id) {
        notify(&previous.events, cancelled(request_id, Some(&previous)));
        publish(session_id);
    }
}

pub(crate) fn cancel(
    session_id: &str,
    request_id: u64,
    events: &mpsc::UnboundedSender<ServerEvent>,
) {
    let mut pending = switches();
    let previous = pending.remove(session_id);
    let event = cancelled(request_id, previous.as_ref());
    if let Some(previous) = &previous
        && !previous.events.same_channel(events)
    {
        notify(&previous.events, event.clone());
    }
    notify(events, event);
    drop(pending);
    if previous.is_some() {
        publish(session_id);
    }
}

pub(crate) fn target(session_id: &str) -> Option<String> {
    switches().get(session_id).map(|entry| entry.model.clone())
}

pub(crate) fn apply(agent: &mut Agent, generation: Option<u64>) {
    let entry = {
        let session_id = agent.session_id();
        let mut pending = switches();
        if generation.is_some_and(|generation| {
            pending
                .get(session_id)
                .is_none_or(|entry| entry.generation != generation)
        }) {
            return;
        }
        pending.remove(session_id)
    };
    if let Some(entry) = entry {
        (entry.apply)(agent, &entry.events);
        publish(agent.session_id());
    }
}

pub(crate) fn apply_deferred(agent: &mut Agent, session_id: &str, generation: u64) {
    if agent.session_id() == session_id {
        apply(agent, Some(generation));
        return;
    }
    let mut pending = switches();
    if pending
        .get(session_id)
        .is_some_and(|entry| entry.generation == generation)
        && let Some(previous) = pending.remove(session_id)
    {
        notify(&previous.events, cancelled(0, Some(&previous)));
        drop(pending);
        publish(session_id);
    }
}

fn publish(session_id: &str) {
    crate::bus::Bus::global().publish(crate::bus::BusEvent::SessionProviderChanged {
        session_id: session_id.to_owned(),
    });
}
