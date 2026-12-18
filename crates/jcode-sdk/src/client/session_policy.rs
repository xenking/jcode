use super::*;

impl JcodeClient {
    pub fn set_spawn_grant(
        &self,
        session_id: &str,
        target_session_id: &str,
        grant: jcode_session_types::SpawnGrantEdit,
    ) -> Result<()> {
        self.request_ok(ApiRequest::SetSpawnGrant {
            session_id: session_id.into(),
            target_session_id: target_session_id.into(),
            grant,
        })
        .map(drop)
    }

    /// Replace the session's process-local environment overlay. Empty clears it.
    pub fn set_session_env(
        &self,
        session_id: &str,
        env: std::collections::HashMap<String, String>,
    ) -> Result<()> {
        self.request_ok(ApiRequest::SetSessionEnv {
            session_id: session_id.to_string(),
            env,
        })
        .map(drop)
    }

    /// Close a session. The reply arrives after its running turn and queue are released.
    pub fn close_session(&self, session_id: &str) -> Result<(String, u32)> {
        if !self.supports(jcode_harness_api::SESSION_CLOSE_CAPABILITY) {
            return Err(Error::new(
                ErrorKind::InvalidOption,
                "Harness does not support session_close",
            ));
        }
        match self
            .request_ok(ApiRequest::CloseSession {
                session_id: session_id.to_string(),
            })?
            .event
        {
            ApiEvent::SessionClosed {
                session_id,
                dropped_queued_prompts,
            } => Ok((session_id, dropped_queued_prompts)),
            other => Err(unexpected("session_closed", &other)),
        }
    }
}
