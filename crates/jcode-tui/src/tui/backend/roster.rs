use super::{RemoteConnection, Request, Result};

impl RemoteConnection {
    pub(in crate::tui) async fn stop_roster_seat(&mut self, seat_id: &str) -> Result<()> {
        let session_id = self
            .session_id()
            .ok_or_else(|| anyhow::anyhow!("no attached session"))?
            .to_owned();
        let id = self.next_request_id;
        self.next_request_id += 1;
        self.send_request(Request::CommStop {
            id,
            session_id,
            target_session: format!("seat:{seat_id}"),
            force: None,
        })
        .await
    }
}
