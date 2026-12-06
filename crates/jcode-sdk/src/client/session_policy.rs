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
}
