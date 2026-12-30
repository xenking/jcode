use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use jcode_harness_api::{
    MAX_TRANSCRIBE_STREAM_SAMPLES, TRANSCRIBE_STREAM_CAPABILITY, TranscribeOp, TranscribeStream,
};

/// A connection-private recording. Drop sends a best-effort cancellation.
#[must_use]
pub struct TranscriptionStream {
    client: JcodeClient,
    id: u64,
    active: bool,
}

impl std::fmt::Debug for TranscriptionStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TranscriptionStream")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl JcodeClient {
    /// Start a recording on the configured streaming backend. Run on an audio
    /// worker, never the UI thread or the capture callback.
    pub fn transcribe_stream_start(&self) -> Result<TranscriptionStream> {
        if !self.supports(TRANSCRIBE_STREAM_CAPABILITY) {
            return Err(Error::new(
                ErrorKind::UnsupportedCapability,
                "This host does not support live transcription.",
            ));
        }
        let stream = TranscriptionStream {
            client: self.clone(),
            id: self.inner.next_id.fetch_add(1, Ordering::Relaxed),
            active: true,
        };
        stream.exchange(TranscribeOp::Start, None)?;
        Ok(stream)
    }
}

impl TranscriptionStream {
    /// Push up to one second of 16 kHz mono PCM. Replace the whole preview
    /// when this returns Some. Cancel on failure, never replay audio.
    pub fn push(&mut self, samples: &[i16]) -> Result<Option<String>> {
        if samples.is_empty() || samples.len() > MAX_TRANSCRIBE_STREAM_SAMPLES {
            return Err(Error::new(
                ErrorKind::InvalidOption,
                "Expected 1 to 16000 mono samples at 16 kHz.",
            ));
        }
        let pcm: Vec<_> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        self.exchange(TranscribeOp::Push, Some(STANDARD.encode(pcm)))
    }

    /// Fetch a changed preview without sending new audio.
    pub fn poll(&mut self) -> Result<Option<String>> {
        self.exchange(TranscribeOp::Poll, None)
    }

    /// End the recording and wait for a final transcript, possibly empty.
    pub fn finish(mut self) -> Result<String> {
        let result = self.exchange(TranscribeOp::Finish, None)?;
        self.active = false;
        result.ok_or_else(invalid_reply)
    }

    /// Discard the recording and all pending previews.
    pub fn cancel(mut self) -> Result<()> {
        self.exchange(TranscribeOp::Cancel, None)?;
        self.active = false;
        Ok(())
    }

    fn request(&self, op: TranscribeOp, pcm: Option<String>) -> ApiRequest {
        ApiRequest::TranscribeStream(TranscribeStream {
            stream_id: self.id,
            op,
            pcm,
        })
    }

    fn exchange(&self, op: TranscribeOp, pcm: Option<String>) -> Result<Option<String>> {
        let finish = op == TranscribeOp::Finish;
        let timeout = Duration::from_secs(if finish { 30 } else { 2 });
        let frame = self
            .client
            .request_with_timeout(self.request(op, pcm), Some(timeout))?;
        match frame.event {
            ApiEvent::TranscriptStream(reply)
                if reply.stream_id == self.id && reply.finished == finish =>
            {
                Ok(reply.text)
            }
            ApiEvent::Error { code, message } => Err(Error::new(ErrorKind::Harness(code), message)),
            _ => Err(invalid_reply()),
        }
    }
}

fn invalid_reply() -> Error {
    Error::new(
        ErrorKind::UnexpectedReply,
        "Invalid live transcription reply.",
    )
}

impl Drop for TranscriptionStream {
    fn drop(&mut self) {
        if self.active {
            drop(self.client.notify(self.request(TranscribeOp::Cancel, None)));
        }
    }
}
