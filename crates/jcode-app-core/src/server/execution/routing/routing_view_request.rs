//! Wire handler for `routing_view`: the routing configuration with live usage.

use crate::protocol::ServerEvent;

pub(super) async fn reply(id: u64) -> ServerEvent {
    let now = chrono::Utc::now().timestamp();
    // Reading credential metadata touches the config and the key store.
    match tokio::task::spawn_blocking(move || jcode_base::routing_accounts::view(now)).await {
        Ok(view) => ServerEvent::RoutingView { id, view },
        Err(error) => ServerEvent::Error {
            id,
            message: format!("Routing view failed: {error}"),
            retry_after_secs: None,
        },
    }
}

/// Run a slow reply off the connection loop and deliver it on the client event channel.
pub(super) fn spawn_reply(
    build: impl Future<Output = ServerEvent> + Send + 'static,
    tx: tokio::sync::mpsc::UnboundedSender<ServerEvent>,
) {
    crate::runtime_activity::spawn(async move {
        if tx.send(build.await).is_err() {
            crate::logging::debug("Routing view client disconnected before reply");
        }
    });
}

/// Set or clear one account's multiplier override. The caller awaits this, so
/// config writes from one connection land in request order; the returned
/// future builds the refreshed view and is safe to run off the connection loop.
pub(super) async fn apply_multiplier(
    id: u64,
    account: String,
    multiplier: Option<f64>,
) -> Result<impl Future<Output = ServerEvent> + Send + 'static, Box<ServerEvent>> {
    let written = tokio::task::spawn_blocking(move || {
        jcode_base::routing_accounts::set_multiplier(&account, multiplier)
    })
    .await;
    match written {
        Ok(Ok(())) => Ok(reply(id)),
        Ok(Err(error)) => Err(Box::new(ServerEvent::Error {
            id,
            message: error.to_string(),
            retry_after_secs: None,
        })),
        Err(error) => Err(Box::new(ServerEvent::Error {
            id,
            message: format!("Routing multiplier failed: {error}"),
            retry_after_secs: None,
        })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ServerEvent;

    fn capacity<'a>(
        event: &'a ServerEvent,
        id: &str,
    ) -> &'a jcode_session_types::routing::RoutingCapacityView {
        let ServerEvent::RoutingView { view, .. } = event else {
            panic!("expected routing view, got {event:?}");
        };
        view.accounts
            .iter()
            .find(|account| account.id == id)
            .and_then(|account| account.capacity.as_ref())
            .expect("account capacity")
    }

    #[tokio::test]
    async fn blocked_build_does_not_block_the_caller() {
        let gate = std::sync::Arc::new(tokio::sync::Notify::new());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let g = gate.clone();
        spawn_reply(
            async move {
                g.notified().await;
                ServerEvent::Done { id: 7 }
            },
            tx,
        );
        // Caller returned already; a "ping" proceeds while the build is blocked.
        assert!(rx.try_recv().is_err());
        gate.notify_one();
        assert!(matches!(rx.recv().await, Some(ServerEvent::Done { id: 7 })));
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // serializes JCODE_HOME across the async handler
    async fn set_and_clear_multiplier_persist_and_return_the_view() {
        let _lock = jcode_base::storage::lock_test_env();
        let home = tempfile::tempdir().unwrap();
        let previous = jcode_env::var_os("JCODE_HOME");
        crate::env::set_var("JCODE_HOME", home.path());
        std::fs::write(
            home.path().join("config.toml"),
            "[routing]\nmode = \"auto\"\n\n[[routing.accounts]]\nid = \"claude:team\"\n",
        )
        .unwrap();
        jcode_base::config::Config::invalidate_cache();

        let set = apply_multiplier(1, "claude:team".into(), Some(20.0))
            .await
            .expect("multiplier write")
            .await;
        let cap = capacity(&set, "claude:team");
        assert_eq!(cap.multiplier, 20.0);
        assert_eq!(cap.effective_scale, 20.0);
        assert_eq!(cap.scale_source, "plan default");
        let text = std::fs::read_to_string(home.path().join("config.toml")).unwrap();
        assert!(text.contains("multiplier = 20.0"), "{text}");

        let clear = apply_multiplier(2, "claude:team".into(), None)
            .await
            .expect("multiplier write")
            .await;
        assert_eq!(capacity(&clear, "claude:team").multiplier, 1.0);
        let text = std::fs::read_to_string(home.path().join("config.toml")).unwrap();
        assert!(!text.contains("multiplier"), "{text}");

        let unknown = apply_multiplier(3, "claude:missing".into(), Some(5.0)).await;
        assert!(
            matches!(unknown, Err(error) if matches!(*error, ServerEvent::Error { id: 3, .. }))
        );

        match previous {
            Some(value) => crate::env::set_var("JCODE_HOME", value),
            None => crate::env::remove_var("JCODE_HOME"),
        }
        jcode_base::config::Config::invalidate_cache();
    }
}
