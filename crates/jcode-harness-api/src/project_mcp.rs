//! Project MCP discovery in the verified local bridge. No client-supplied cwd,
//! command, credential, or connection target. Only a listed server revision
//! can be refreshed or have its startup policy changed.
use serde::{Deserialize, Serialize};

pub const CAPABILITY: &str = "project_mcp_v1";

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    List,
    Server {
        name: String,
        revision: String,
        command: Command,
    },
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    Startup { enabled: bool },
    Refresh,
    Preview { uri: String },
    Lookup { uri: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tool {
    pub name: String,
    pub description: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Skill {
    pub name: String,
    pub uri: String,
    pub description: String,
    pub dynamic: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Server {
    pub name: String,
    pub enabled: bool,
    pub transport: String,
    pub revision: String,
    pub tools: Vec<Tool>,
    pub skills: Vec<Skill>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Preview {
    pub uri: String,
    pub server: String,
    pub text: String,
    pub receipt: String,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Catalog {
    pub servers: Vec<Server>,
    pub notice: Option<String>,
    pub preview: Option<Preview>,
}

impl std::fmt::Debug for Catalog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Catalog")
            .field("servers", &self.servers.len())
            .field("preview", &self.preview.is_some())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ApiEvent, ApiRequest};

    #[test]
    fn typed_actions_hide_skill_content_and_reject_substituted_targets() {
        let value = serde_json::json!({"req":"project_mcp","session_id":"test","action":{
            "op":"server","name":"docs","revision":"r","command":{"kind":"lookup","uri":"skill://private-path/SKILL.md"}
        }});
        let request: ApiRequest = serde_json::from_value(value.clone()).unwrap();
        assert!(!format!("{request:?}").contains("private-path"));
        assert_eq!(serde_json::to_value(request).unwrap(), value);
        let mut bad = value;
        bad["action"]["command"]["command"] = "not accepted".into();
        assert!(serde_json::from_value::<ApiRequest>(bad).is_err());
        let event = ApiEvent::ProjectMcp {
            session_id: "test".into(),
            catalog: Catalog {
                servers: Vec::new(),
                notice: None,
                preview: Some(Preview {
                    uri: "private-path".into(),
                    server: "docs".into(),
                    text: "private-text".into(),
                    receipt: "token".into(),
                }),
            },
        };
        assert!(!format!("{event:?}").contains("private-"));
        assert_eq!(
            serde_json::from_value::<ApiEvent>(serde_json::to_value(&event).unwrap()).unwrap(),
            event
        );
    }
}
