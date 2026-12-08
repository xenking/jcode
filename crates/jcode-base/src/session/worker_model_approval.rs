use super::StoredSpeedSelection;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WorkerModelApproval {
    pub model: String,
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<StoredSpeedSelection>,
}

impl WorkerModelApproval {
    pub fn required_for(model: &str) -> bool {
        let model = model.to_ascii_lowercase();
        model.split([':', '/']).any(|id| {
            let id = id.split(['@', '[']).next().unwrap_or_default().trim();
            id == "fable"
                || id == "astra"
                || id == "claude-fable"
                || id.starts_with("claude-fable-")
                || (id.starts_with("gpt-") && id.split('-').any(|part| part == "astra"))
        })
    }
}
