use serde::{Deserialize, Serialize};
use std::fmt;

pub const TRANSCRIBE_STREAM_CAPABILITY: &str = "transcribe_stream_v1";
pub const MAX_TRANSCRIBE_STREAM_SAMPLES: usize = 16_000;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TranscribeOp {
    Start,
    Push,
    Poll,
    Finish,
    Cancel,
}

/// At most one active recording per connection. IDs must not be reused.
#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct TranscribeStream {
    pub stream_id: u64,
    pub op: TranscribeOp,
    /// Push only. Standard base64, signed little-endian 16-bit PCM, mono, 16 kHz.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pcm: Option<String>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct TranscriptStream {
    pub stream_id: u64,
    pub finished: bool,
    /// Replace the entire previous preview. Absent if unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

impl fmt::Debug for TranscribeStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TranscribeStream")
            .field("stream_id", &self.stream_id)
            .field("op", &self.op)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for TranscriptStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TranscriptStream")
            .field("stream_id", &self.stream_id)
            .field("finished", &self.finished)
            .finish_non_exhaustive()
    }
}
