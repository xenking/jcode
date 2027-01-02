//! Keep private form submissions, file content, audio and environment values out of logs.
use super::ApiRequest;

impl std::fmt::Debug for ApiRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Self::ReplyWithAttachments { attachments, .. } = self {
            return f
                .debug_struct("ReplyWithAttachments")
                .field("count", &attachments.len())
                .finish();
        }
        if let Self::ProjectMcp { .. } = self {
            return f.write_str("ProjectMcp(..)");
        }
        if let Self::SessionGit { action, .. } = self {
            return f.debug_tuple("SessionGit").field(action).finish();
        }
        if let Self::ReplaceSessionFile { content, .. } = self {
            return f
                .debug_struct("ReplaceSessionFile")
                .field("bytes", &content.as_ref().map(String::len))
                .finish_non_exhaustive();
        }
        if let Self::DesktopStatePut {
            space,
            device,
            expected_rev,
            changes,
        } = self
        {
            return f
                .debug_struct("DesktopStatePut")
                .field("space", space)
                .field("device", device)
                .field("expected_rev", expected_rev)
                .field(
                    "keys",
                    &changes.iter().map(|change| &change.key).collect::<Vec<_>>(),
                )
                .finish();
        }
        if let Self::TranscribeStream(stream) = self {
            return stream.fmt(f);
        }
        if let Self::TranscribeAudio { wav, language } = self {
            return f
                .debug_struct("TranscribeAudio")
                .field("wav_base64_bytes", &wav.len())
                .field("language", language)
                .finish();
        }
        if let Self::SetSessionEnv { session_id, .. } = self {
            return f
                .debug_struct("SetSessionEnv")
                .field("session_id", session_id)
                .field("env", &"[REDACTED]")
                .finish();
        }
        match serde_json::to_value(self) {
            Ok(value) => std::fmt::Debug::fmt(&value, f),
            Err(_) => f.write_str("ApiRequest([unavailable])"),
        }
    }
}
