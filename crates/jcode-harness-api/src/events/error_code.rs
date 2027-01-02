use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    UnsupportedVersion,
    UnknownRequest,
    UnknownSession,
    /// The requested session is held by another owner or processing a turn.
    /// Only opt-in clients receive this refusal. No mutation was applied.
    SessionBusy,
    /// The requested queued skill is absent from the daemon's registry.
    UnknownSkill,
    InvalidRequest,
    Internal,
    /// The connection no longer has a pending ask with this ID.
    AskNotPending,
    /// The submitted answer was for an older revision. The ask remains pending.
    AskRevisionChanged,
    /// The submission has an invalid field. The ask remains pending.
    AskFieldInvalid,
    /// `TranscribeAudio`: the selected dictation backend has no key or account
    /// on this machine, or cannot take uploaded audio at all.
    TranscriptionNotConfigured,
    /// `TranscribeAudio`: the backend was reached and failed, rejected the
    /// audio or key, or could not be reached.
    TranscriptionUnavailable,
    /// `TranscribeAudio`: no answer within `[dictation] timeout_secs`.
    TranscriptionTimeout,
    /// `TranscribeAudio`: the recording is over the size limit.
    AudioTooLarge,
    /// This connection's peer role does not allow the request. Retrying on
    /// the same connection cannot succeed.
    PermissionDenied,
}
