use super::{
    Agent, Arc, BusEvent, ModelCatalogRetry, Mutex, PublishedCatalog, ServerEvent,
    publish_available_models_for_client, todos_event_key,
};
use crate::server::client_writer::{side_panel_for_client, todos_snapshot_event};
use tokio::sync::{broadcast::error::RecvError, mpsc::UnboundedSender};

#[derive(Default)]
pub(super) struct ClientBusUpdates {
    pub(super) catalog_retry: ModelCatalogRetry,
    pub(super) last_available_models_snapshot: PublishedCatalog,
    pub(super) last_pushed_todos: Option<(String, String)>,
}
fn send_update(tx: &UnboundedSender<ServerEvent>, event: ServerEvent) {
    if tx.send(event).is_err() {
        crate::logging::debug("Client disconnected before bus update");
    }
}

impl ClientBusUpdates {
    pub(super) async fn wait_for_catalog(&self) {
        match self.catalog_retry.deadline {
            Some(deadline) => tokio::time::sleep_until(deadline).await,
            None => std::future::pending::<()>().await,
        }
    }

    pub(super) async fn refresh_catalog(
        &mut self,
        agent: &Arc<Mutex<Agent>>,
        connection_id: &str,
        tx: &UnboundedSender<ServerEvent>,
    ) {
        match publish_available_models_for_client(
            agent,
            tx,
            &mut self.last_available_models_snapshot,
            connection_id,
        )
        .await
        {
            Ok(true) => self.catalog_retry.complete(),
            Ok(false) => self.catalog_retry.busy(),
            Err(error) => {
                crate::logging::warn(&format!("Model catalog build task failed: {error}"));
                self.catalog_retry.failed();
            }
        }
    }

    fn push_todos(&mut self, session_id: &str, tx: &UnboundedSender<ServerEvent>) {
        let event = todos_snapshot_event(session_id);
        let key = todos_event_key(&event);
        if key != self.last_pushed_todos {
            self.last_pushed_todos = key;
            send_update(tx, event);
        }
    }

    pub(super) fn forward(
        &mut self,
        bus_event: Result<BusEvent, RecvError>,
        client_session_id: &str,
        tx: &UnboundedSender<ServerEvent>,
        model_usage_updates_enabled: bool,
        supports_pdf_panels: bool,
    ) {
        match bus_event {
            Ok(BusEvent::ModelUsageUpdated(route)) if model_usage_updates_enabled => {
                send_update(tx, ServerEvent::ModelUsageUpdated { route });
            }
            Ok(BusEvent::ModelsUpdated) => {
                self.catalog_retry.queue();
            }
            Ok(BusEvent::TodoStateStored(session_id)) if session_id == client_session_id => {
                self.push_todos(client_session_id, tx);
            }
            Err(RecvError::Lagged(_)) => {
                self.catalog_retry.queue();
                self.push_todos(client_session_id, tx);
            }
            Ok(BusEvent::BatchProgress(progress)) if progress.session_id == client_session_id => {
                send_update(tx, ServerEvent::BatchProgress { progress });
            }
            Ok(BusEvent::SidePanelUpdated(update)) if update.session_id == client_session_id => {
                send_update(
                    tx,
                    ServerEvent::SidePanelState {
                        snapshot: side_panel_for_client(update.snapshot, supports_pdf_panels),
                    },
                );
            }
            Ok(BusEvent::AppletsUpdated(update)) if update.session_id == client_session_id => {
                send_update(
                    tx,
                    ServerEvent::AppletState {
                        session_id: update.session_id,
                        snapshot: update.snapshot,
                    },
                );
            }
            _ => {}
        }
    }
}
