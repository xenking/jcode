use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::Duration;

use jcode_agent_runtime::InterruptSignal;
use jcode_base::egress::RequiredProxyUnavailable;
use tokio::sync::Notify;

pub(crate) fn keepalive() -> crate::protocol::ServerEvent {
    crate::protocol::ServerEvent::Pong {
        id: 0,
        native_ssh_protocol: None,
        capabilities: Vec::new(),
        user_connected_session_ids: None,
        daemon_identity: None,
        user_connected_session_dirs: None,
    }
}

static WAITING: LazyLock<Mutex<HashMap<String, Arc<Notify>>>> = LazyLock::new(Mutex::default);

fn waiting() -> MutexGuard<'static, HashMap<String, Arc<Notify>>> {
    WAITING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) fn retry_now(session_id: &str) {
    let wake = waiting().get(session_id).cloned();
    if let Some(wake) = wake {
        wake.notify_one();
    }
}

struct Wait<'a> {
    session_id: &'a str,
    wake: Arc<Notify>,
}

impl Drop for Wait<'_> {
    fn drop(&mut self) {
        let mut waiting = waiting();
        if waiting
            .get(self.session_id)
            .is_some_and(|wake| Arc::ptr_eq(wake, &self.wake))
        {
            waiting.remove(self.session_id);
        }
    }
}

/// Park the reserved turn until its exact proxy accepts connections. A user
/// wake bypasses the cached failure but never bypasses the egress restriction.
pub(crate) async fn until_reachable(
    session_id: &str,
    proxy: &RequiredProxyUnavailable,
    cancel: &InterruptSignal,
    announce: impl FnOnce(String),
    mut keepalive: impl FnMut(),
) -> bool {
    let wait = Wait {
        session_id,
        wake: Arc::new(Notify::new()),
    };
    waiting().insert(session_id.to_owned(), Arc::clone(&wait.wake));
    announce(crate::protocol::waiting_for_egress_phase(
        proxy.name(),
        proxy.kind(),
    ));

    let mut delay = Duration::from_secs(1);
    let mut heartbeat = tokio::time::interval(Duration::from_secs(20));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    heartbeat.tick().await;
    let cancel = cancel.notified();
    tokio::pin!(cancel);
    loop {
        let next_probe = async {
            let sleep = tokio::time::sleep(delay);
            tokio::pin!(sleep);
            let force = loop {
                tokio::select! {
                    _ = &mut sleep => break false,
                    _ = wait.wake.notified() => break true,
                    _ = heartbeat.tick() => keepalive(),
                }
            };
            proxy.probe(force).await
        };
        tokio::select! {
            biased;
            _ = &mut cancel => return false,
            reachable = next_probe => {
                if reachable {
                    return true;
                }
            }
        }
        delay = (delay * 2).min(Duration::from_secs(15));
    }
}
