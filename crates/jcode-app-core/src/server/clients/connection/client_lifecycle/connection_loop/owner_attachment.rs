use super::*;

impl ClientConnection {
    pub(super) async fn ensure_owner_attachment(&mut self) -> bool {
        let newly_attached = self
            .stdin_attachment
            .as_ref()
            .is_none_or(|route| !route.session_is(&self.client_session_id));
        if newly_attached {
            let attachment = crate::tool::interactive::attach_connection(
                &self.client_session_id,
                self.stdin_req_tx.clone(),
                self.owner_ui(),
                crate::tool::interactive::client_label(self.connection_client_name.as_deref()),
                Some(self.client_event_tx.clone()),
            );
            self.stdin_attachment = Some(attachment);
        }
        if let Some(attachment) = self.stdin_attachment.as_mut() {
            attachment.set_desktop_capabilities(self.desktop);
        }
        if newly_attached {
            super::super::super::ask_chain::attached_owner_available(
                &self.env.swarm_members,
                &self.client_session_id,
            )
            .await;
        }
        newly_attached
    }
}
