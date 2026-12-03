use serde::{Deserialize, Serialize};

/// Client-provided MCP server. This definition travels only on the live socket.
#[derive(Clone, Serialize, Deserialize)]
pub struct SessionMcpServer {
    pub name: String,
    #[serde(flatten)]
    pub transport: SessionMcpTransport,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum SessionMcpTransport {
    Stdio {
        command: String,
        args: Vec<String>,
        env: Vec<SessionMcpSetting>,
    },
    Http {
        url: String,
        headers: Vec<SessionMcpSetting>,
    },
    Sse {
        url: String,
        headers: Vec<SessionMcpSetting>,
    },
}

#[derive(Clone, Serialize, Deserialize)]
pub struct SessionMcpSetting {
    pub name: String,
    pub value: String,
}
