use super::Request;

impl std::fmt::Debug for Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Self::ReplyWithAttachments { id, .. } = self {
            return f
                .debug_struct("ReplyWithAttachments")
                .field("id", id)
                .finish();
        }
        if let Self::SetSessionEnv { id, .. } = self {
            return f
                .debug_struct("SetSessionEnv")
                .field("id", id)
                .field("env", &"[REDACTED]")
                .finish();
        }
        if let Self::SetSessionMcp { id, .. } = self {
            return f.debug_struct("SetSessionMcp").field("id", id).finish();
        }
        match serde_json::to_value(self) {
            Ok(value) => std::fmt::Debug::fmt(&value, f),
            Err(_) => f.write_str("Request([unavailable])"),
        }
    }
}
