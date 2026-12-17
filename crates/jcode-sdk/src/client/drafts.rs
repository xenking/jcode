//! What a new conversation would offer on the runtime machine, read before
//! it exists: its model routes and its skills.
use super::*;

impl JcodeClient {
    /// Routes and default model for a new local conversation. Does not create one.
    pub fn list_draft_models(
        &self,
    ) -> Result<(Option<String>, Vec<jcode_harness_api::ModelRouteInfo>)> {
        if !self.supports("draft_model_catalog") {
            return Ok((None, Vec::new()));
        }
        match self.request_ok(ApiRequest::ListDraftModels)?.event {
            ApiEvent::DraftModels { current, routes } => Ok((current, routes)),
            other => Err(unexpected("draft_models", &other)),
        }
    }

    /// The skills a new session in `working_dir` would offer on the runtime
    /// machine, as `/skills` listing entries. Empty when the bridge cannot
    /// list them before a session exists.
    pub fn list_draft_skills(&self, working_dir: Option<&str>) -> Result<Vec<serde_json::Value>> {
        if !self.supports(jcode_harness_api::DRAFT_SKILLS_CAPABILITY) {
            return Ok(Vec::new());
        }
        let request = ApiRequest::ListDraftSkills {
            working_dir: working_dir.map(str::to_owned),
        };
        match self.request_ok(request)?.event {
            ApiEvent::DraftSkills { skills } => Ok(skills),
            other => Err(unexpected("draft_skills", &other)),
        }
    }
}
