//! Private dictation requests run in the owning bridge connection.
//!
//! The backend lives outside this crate because the voice crate sits above the
//! shared runtime that links this one. A binary that has a backend calls
//! [`install_audio_transcriber`] once at startup; without one the capability is
//! not advertised and the request is an unknown request.
use base64::{Engine, engine::general_purpose::STANDARD};
use jcode_harness_api::{
    ApiEvent, ErrorCode, MAX_TRANSCRIBE_STREAM_SAMPLES, MAX_TRANSCRIBE_WAV_BASE64_BYTES,
    MAX_TRANSCRIBE_WAV_BYTES, ServerFrame, TRANSCRIBE_STREAM_CAPABILITY, TranscribeOp,
    TranscribeStream, TranscriptStream,
};
use serde_json::Value;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use tokio::sync::{mpsc, watch};
use tokio::time::{Duration, Instant, timeout_at};

pub type LiveTranscription = Pin<Box<dyn Future<Output = Result<String, TranscribeError>> + Send>>;

/// Why a transcription failed, in terms the client can branch on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscribeError {
    pub code: ErrorCode,
    /// One sentence for the user. Never carries keys, audio or provider bodies.
    pub message: String,
}

/// A dictation backend for finished recordings and optional live audio.
pub trait AudioTranscriber: Send + Sync + 'static {
    /// Whether the configured backend can ever take uploaded audio. The
    /// `transcribe_v1` capability follows this; missing keys still surface as
    /// an error on the request.
    fn available(&self) -> bool;

    fn streaming_available(&self) -> bool {
        false
    }

    /// Full preview revisions. Closing PCM requests finalization. Dropping
    /// the returned future must stop all provider work immediately.
    fn stream(
        &self,
        _pcm: mpsc::Receiver<Vec<i16>>,
        _preview: watch::Sender<Option<String>>,
    ) -> Option<LiveTranscription> {
        None
    }

    /// Transcribe one mono PCM16 WAV. Dropping the future cancels the work.
    fn transcribe(
        &self,
        wav: Vec<u8>,
        language: Option<String>,
    ) -> Pin<Box<dyn Future<Output = Result<String, TranscribeError>> + Send>>;
}

static INSTALLED: OnceLock<Arc<dyn AudioTranscriber>> = OnceLock::new();

/// Install the process-wide backend. The first call wins.
pub fn install_audio_transcriber(transcriber: Arc<dyn AudioTranscriber>) {
    let _ = INSTALLED.set(transcriber);
}

pub(crate) fn installed() -> Option<Arc<dyn AudioTranscriber>> {
    INSTALLED.get().cloned()
}

/// A transcription in flight on one connection. Polled by the connection's own
/// loop, so closing the connection drops it and cancels the backend call.
pub(crate) type Transcription = Pin<Box<dyn Future<Output = ServerFrame> + Send>>;

/// Check the request and start the backend, or return the error reply to send.
/// Every limit is enforced here, before the backend can touch the network.
pub(crate) fn start(
    transcriber: Option<&Arc<dyn AudioTranscriber>>,
    busy: bool,
    request: Value,
    received: std::time::Instant,
    pending: &mut crate::timing::Pending,
) -> Result<Transcription, Box<ServerFrame>> {
    let id = request["id"].as_u64().unwrap_or(0);
    let fail = |code, message: &str| {
        Box::new(ServerFrame::reply(
            id,
            ApiEvent::Error {
                code,
                message: message.into(),
            },
        ))
    };
    let Some(transcriber) = transcriber else {
        return Err(fail(
            ErrorCode::UnknownRequest,
            "This runtime cannot transcribe audio.",
        ));
    };
    if busy {
        return Err(fail(
            ErrorCode::InvalidRequest,
            "A transcription is already running on this connection.",
        ));
    }
    let Some(encoded) = request["wav"].as_str() else {
        return Err(fail(
            ErrorCode::InvalidRequest,
            "`wav` must be a base64 string.",
        ));
    };
    let too_large = || {
        fail(
            ErrorCode::AudioTooLarge,
            "The recording is larger than 10 MiB. Record a shorter clip.",
        )
    };
    if encoded.len() > MAX_TRANSCRIBE_WAV_BASE64_BYTES {
        return Err(too_large());
    }
    let language = match &request["language"] {
        Value::Null => None,
        Value::String(language) => Some(language.clone()),
        _ => {
            return Err(fail(
                ErrorCode::InvalidRequest,
                "`language` must be a string.",
            ));
        }
    };
    let wav = STANDARD
        .decode(encoded)
        .map_err(|_| fail(ErrorCode::InvalidRequest, "`wav` is not valid base64."))?;
    if wav.len() > MAX_TRANSCRIBE_WAV_BYTES {
        return Err(too_large());
    }
    drop(request);
    let work = transcriber.transcribe(wav, language);
    pending.begin(id, "transcribe_audio", received, received.elapsed());
    Ok(Box::pin(async move {
        ServerFrame::reply(
            id,
            match work.await {
                Ok(text) => ApiEvent::AudioTranscript { text },
                Err(error) => ApiEvent::Error {
                    code: error.code,
                    message: error.message,
                },
            },
        )
    }))
}

const IDLE: Duration = Duration::from_secs(20);
const LIMIT: Duration = Duration::from_secs(300);
const FINISH: Duration = Duration::from_secs(27);
const PCM_CHUNK: usize = 3_200;
const QUEUE: usize = 128; // At most 800 KiB of pending samples during provider setup.

pub(crate) struct Live {
    backend: Option<Arc<dyn AudioTranscriber>>,
    active: Option<Recording>,
    failure: Option<(u64, ErrorCode)>,
}

struct Recording {
    id: u64,
    work: LiveTranscription,
    pcm: Option<mpsc::Sender<Vec<i16>>>,
    preview: watch::Receiver<Option<String>>,
    samples: usize,
    limit: Instant,
    deadline: Instant,
    finish_id: Option<u64>,
}

impl Live {
    pub(crate) fn new(
        backend: Option<Arc<dyn AudioTranscriber>>,
        capabilities: &mut Vec<String>,
    ) -> Self {
        let backend = backend.filter(|b| b.available() && b.streaming_available());
        if backend.is_some() {
            capabilities.push(TRANSCRIBE_STREAM_CAPABILITY.into());
        }
        Self {
            backend,
            active: None,
            failure: None,
        }
    }

    pub(crate) fn active(&self) -> bool {
        self.active.is_some()
    }

    pub(crate) fn request(&mut self, request: Value, uploading: bool) -> Vec<ServerFrame> {
        let id = request["id"].as_u64().unwrap_or(0);
        let Ok(op) = serde_json::from_value::<TranscribeStream>(request) else {
            return vec![error(id, ErrorCode::InvalidRequest)];
        };
        if op.stream_id == 0 || (op.op == TranscribeOp::Push) != op.pcm.is_some() {
            return vec![error(id, ErrorCode::InvalidRequest)];
        }
        let stream = op.stream_id;
        let Some(backend) = &self.backend else {
            return vec![error(id, ErrorCode::UnknownRequest)];
        };
        if op.op == TranscribeOp::Start {
            if uploading || self.active() {
                return vec![error(id, ErrorCode::InvalidRequest)];
            }
            let (pcm, audio) = mpsc::channel(QUEUE);
            let (updates, preview) = watch::channel(None);
            let Some(work) = backend.stream(audio, updates) else {
                return vec![error(id, ErrorCode::TranscriptionNotConfigured)];
            };
            let now = Instant::now();
            self.failure = None;
            self.active = Some(Recording {
                id: stream,
                work,
                pcm: Some(pcm),
                preview,
                samples: 0,
                limit: now + LIMIT,
                deadline: now + IDLE,
                finish_id: None,
            });
            return vec![reply(id, stream, false, None)];
        }
        let current = self.active.as_mut().filter(|r| r.id == stream);
        if op.op == TranscribeOp::Cancel {
            let mut frames = Vec::new();
            if let Some(recording) = current {
                if let Some(finish) = recording.finish_id {
                    frames.push(error(finish, ErrorCode::TranscriptionUnavailable));
                }
                self.active = None;
            }
            frames.push(reply(id, stream, false, None));
            return frames;
        }
        let Some(recording) = current.filter(|r| r.finish_id.is_none()) else {
            let code = self
                .failure
                .filter(|(s, _)| *s == stream)
                .map_or(ErrorCode::InvalidRequest, |(_, code)| code);
            return vec![error(id, code)];
        };
        if op.op == TranscribeOp::Finish {
            recording.pcm = None;
            recording.finish_id = Some(id);
            recording.deadline = Instant::now() + FINISH;
            return Vec::new();
        }
        if let Some(pcm) = op.pcm
            && let Err(code) = recording.push(&pcm)
        {
            self.active = None;
            return vec![error(id, code)];
        }
        let latest = recording.preview.borrow_and_update();
        let text = if latest.has_changed() {
            latest.clone()
        } else {
            None
        };
        vec![reply(id, stream, false, text)]
    }

    pub(crate) async fn next(&mut self) -> Option<ServerFrame> {
        let recording = self.active.as_mut()?;
        let result = match timeout_at(recording.deadline, &mut recording.work).await {
            Ok(result) => result.map_err(|e| e.code),
            Err(_) => Err(ErrorCode::TranscriptionTimeout),
        };
        let recording = self.active.take()?;
        let Some(id) = recording.finish_id else {
            self.failure = Some((
                recording.id,
                result.err().unwrap_or(ErrorCode::TranscriptionUnavailable),
            ));
            return None;
        };
        Some(match result {
            Ok(text) => reply(id, recording.id, true, Some(text)),
            Err(code) => error(id, code),
        })
    }
}

impl Recording {
    fn push(&mut self, pcm: &str) -> Result<(), ErrorCode> {
        const MAX_BYTES: usize = MAX_TRANSCRIBE_STREAM_SAMPLES * 2;
        if pcm.len() > MAX_BYTES.div_ceil(3) * 4 {
            return Err(ErrorCode::AudioTooLarge);
        }
        let bytes = STANDARD
            .decode(pcm)
            .map_err(|_| ErrorCode::InvalidRequest)?;
        let (samples, tail) = bytes.as_chunks::<2>();
        if samples.is_empty() || !tail.is_empty() {
            return Err(ErrorCode::InvalidRequest);
        }
        self.samples += samples.len();
        if bytes.len() > MAX_BYTES || self.samples > LIMIT.as_secs() as usize * 16_000 {
            return Err(ErrorCode::AudioTooLarge);
        }
        let tx = self.pcm.as_ref().ok_or(ErrorCode::InvalidRequest)?;
        let chunks = samples.chunks(PCM_CHUNK);
        let slots = tx
            .try_reserve_many(chunks.len())
            .map_err(|_| ErrorCode::TranscriptionUnavailable)?;
        for (chunk, slot) in chunks.zip(slots) {
            slot.send(chunk.iter().copied().map(i16::from_le_bytes).collect());
        }
        self.deadline = self.limit.min(Instant::now() + IDLE);
        Ok(())
    }
}

fn reply(id: u64, stream_id: u64, finished: bool, text: Option<String>) -> ServerFrame {
    ServerFrame::reply(
        id,
        ApiEvent::TranscriptStream(TranscriptStream {
            stream_id,
            finished,
            text,
        }),
    )
}

fn error(id: u64, code: ErrorCode) -> ServerFrame {
    let message = match code {
        ErrorCode::InvalidRequest => "Invalid live transcription request.",
        ErrorCode::AudioTooLarge => "The recording exceeds the audio limit.",
        ErrorCode::TranscriptionTimeout => "Live transcription timed out.",
        _ => "Live transcription is unavailable.",
    }
    .to_owned();
    ServerFrame::reply(id, ApiEvent::Error { code, message })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sample_and_time_limits_drop_the_provider_without_a_late_preview() {
        let (pcm, mut audio) = mpsc::channel(1);
        let (updates, preview) = watch::channel(Some("private".to_string()));
        let now = Instant::now();
        let mut recording = Recording {
            id: 1,
            work: Box::pin(std::future::pending()),
            pcm: Some(pcm),
            preview,
            samples: 4_799_999,
            limit: now + LIMIT,
            deadline: now,
            finish_id: None,
        };
        recording.push("AAA=").unwrap();
        assert_eq!(audio.try_recv().unwrap(), [0]);
        assert_eq!(recording.push("AAA="), Err(ErrorCode::AudioTooLarge));
        recording.deadline = now;
        let mut live = Live {
            backend: None,
            active: Some(recording),
            failure: None,
        };
        assert!(live.next().await.is_none());
        assert!(!live.active());
        assert_eq!(live.failure, Some((1, ErrorCode::TranscriptionTimeout)));
        assert!(audio.is_closed());
        assert!(updates.is_closed());
    }
}
