//! Forward unsolicited daemon events while no ACP request owns the stream.

use super::{reconnect::IdleEvent, *};

impl AcpRuntime {
    pub(super) fn client_capabilities(&self) -> AcpClientCapabilities {
        *self
            .client_capabilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn event_mapper(&self, session: &DaemonSession) -> EventMapper {
        EventMapper::new(session.id().to_owned(), self.profile)
            .with_client_capabilities(self.client_capabilities())
            .with_activity(session.activity())
    }

    pub(super) async fn register_session(&self, mut session: DaemonSession) {
        let session_id = session.id().to_owned();
        let idle = session.take_idle_events();
        let mut mapper = self.event_mapper(&session);
        if let Some(previous) = self
            .sessions
            .lock()
            .await
            .insert(session_id.clone(), Arc::new(session))
        {
            previous.disconnect();
        }
        if let Some(mut idle) = idle {
            let runtime = AcpRuntime {
                sessions: Default::default(),
                ..self.clone()
            };
            tokio::spawn(async move {
                while let Some(event) = idle.recv().await {
                    let result = match event {
                        IdleEvent::Daemon(event) => {
                            runtime
                                .write_idle_event(&session_id, &mut mapper, *event)
                                .await
                        }
                        IdleEvent::Reattached(options) => {
                            runtime
                                .write_config_options_update(&session_id, options)
                                .await
                        }
                    };
                    if let Err(error) = result {
                        crate::logging::warn(&format!(
                            "ACP: stopping idle drain for {session_id}: {error:#}"
                        ));
                        break;
                    }
                }
            });
        }
    }

    async fn write_idle_event(
        &self,
        session_id: &str,
        mapper: &mut EventMapper,
        event: ServerEvent,
    ) -> Result<()> {
        if self.profile.is_extended() {
            self.write_jcode_extension_event(session_id, &event).await?;
        }
        self.write_routed_updates(session_id, mapper.map_event_routed(event))
            .await
    }

    pub(super) async fn write_routed_updates(
        &self,
        session_id: &str,
        updates: Vec<RoutedUpdate>,
    ) -> Result<()> {
        for RoutedUpdate {
            session_id: target,
            update,
        } in updates
        {
            self.write_notification(
                "session/update",
                json!({
                    "sessionId": target.as_deref().unwrap_or(session_id),
                    "update": update,
                }),
            )
            .await?;
        }
        Ok(())
    }
}
