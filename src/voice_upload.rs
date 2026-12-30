//! Lets a paired device (a phone over the Harness gateway) use this machine's
//! dictation backend. The harness bridge cannot link the voice crate, so the
//! executable installs this adapter at startup.
use jcode_harness_api::ErrorCode;
use jcode_harness_api_server::{
    AudioTranscriber, LiveTranscription, TranscribeError, install_audio_transcriber,
};
use jcode_voice::{SonioxEvent, SonioxSession, StreamingBackend, StreamingPlan, VoiceError};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, atomic::AtomicBool};
use tokio::sync::{mpsc, watch};

struct ConfiguredDictation;

fn soniox_plan() -> Option<StreamingPlan> {
    jcode_voice::live_soniox_plan(
        &crate::config::config().dictation,
        StreamingBackend::api_key,
    )
}

impl AudioTranscriber for ConfiguredDictation {
    fn available(&self) -> bool {
        jcode_voice::upload_supported()
    }

    fn streaming_available(&self) -> bool {
        soniox_plan().is_some()
    }

    fn stream(
        &self,
        pcm: mpsc::Receiver<Vec<i16>>,
        preview: watch::Sender<Option<String>>,
    ) -> Option<LiveTranscription> {
        Some(Box::pin(stream_soniox(soniox_plan()?, pcm, preview)))
    }

    fn transcribe(
        &self,
        wav: Vec<u8>,
        language: Option<String>,
    ) -> Pin<Box<dyn Future<Output = Result<String, TranscribeError>> + Send>> {
        Box::pin(async move {
            jcode_voice::transcribe_upload(wav, language.as_deref())
                .await
                .map_err(refusal)
        })
    }
}

async fn stream_soniox(
    plan: StreamingPlan,
    pcm: mpsc::Receiver<Vec<i16>>,
    preview: watch::Sender<Option<String>>,
) -> Result<String, TranscribeError> {
    let session = SonioxSession::connect_with_model(
        plan.url.as_deref().unwrap_or(jcode_voice::SONIOX_URL),
        &plan.key,
        plan.model.as_deref(),
        Arc::new(AtomicBool::new(false)),
    )
    .await
    .map_err(refusal)?;
    drop(plan);
    session
        .run(pcm, |event| {
            if let SonioxEvent::Partial(text) = event {
                preview.send_replace(Some(text));
            }
        })
        .await
        .map_err(refusal)
}

pub(crate) fn install() {
    install_audio_transcriber(Arc::new(ConfiguredDictation));
}

/// The wire code a client branches on. The text is `VoiceError`'s own, which
/// never carries keys, URLs, provider bodies or audio.
fn refusal(error: VoiceError) -> TranscribeError {
    let code = match &error {
        VoiceError::NariNotConfigured
        | VoiceError::SonioxNotConfigured
        | VoiceError::ElevenLabsNotConfigured
        | VoiceError::NotConfigured
        | VoiceError::UploadUnsupported(_) => ErrorCode::TranscriptionNotConfigured,
        VoiceError::InvalidAudio | VoiceError::InvalidLanguage => ErrorCode::InvalidRequest,
        VoiceError::Timeout => ErrorCode::TranscriptionTimeout,
        _ => ErrorCode::TranscriptionUnavailable,
    };
    let message = match error {
        VoiceError::InvalidAudio => "Audio must be a nonempty mono PCM16 WAV of at most 5 minutes and 10 MiB. Nari, Soniox and ElevenLabs need 16 kHz.".to_owned(),
        error => error.to_string(),
    };
    TranscribeError { code, message }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wire_size_limit_is_the_voice_crate_limit() {
        assert_eq!(
            jcode_harness_api::MAX_TRANSCRIBE_WAV_BYTES,
            jcode_voice::MAX_AUDIO_BYTES
        );
    }

    #[test]
    fn failures_map_to_the_code_a_client_branches_on() {
        for (error, code) in [
            (
                VoiceError::SonioxNotConfigured,
                ErrorCode::TranscriptionNotConfigured,
            ),
            (
                VoiceError::UploadUnsupported("external command"),
                ErrorCode::TranscriptionNotConfigured,
            ),
            (VoiceError::InvalidAudio, ErrorCode::InvalidRequest),
            (VoiceError::Timeout, ErrorCode::TranscriptionTimeout),
            (VoiceError::Network, ErrorCode::TranscriptionUnavailable),
            (VoiceError::Http(503), ErrorCode::TranscriptionUnavailable),
            (
                VoiceError::SonioxRejected,
                ErrorCode::TranscriptionUnavailable,
            ),
        ] {
            assert_eq!(refusal(error.clone()).code, code, "{error:?}");
        }
    }

    #[tokio::test]
    async fn soniox_revises_text_before_eof_then_returns_the_provider_final() {
        use futures::{SinkExt, StreamExt};
        use serde_json::json;
        use tokio_tungstenite::tungstenite::Message;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "ws://{}/transcribe-websocket",
            listener.local_addr().unwrap()
        );
        let provider = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let config = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let settings: serde_json::Value = serde_json::from_str(&config).unwrap();
            assert_eq!(settings["model"], "fixture-model");
            assert_eq!(settings["sample_rate"], 16000);
            assert!(settings.get("api_key").is_none());
            let frames = [
                (
                    vec![1, 0, 255, 255],
                    json!({"tokens":[{"text":"inter","is_final":false}]}),
                ),
                (
                    vec![2, 0],
                    json!({"tokens":[{"text":"first","is_final":true},{"text":" next","is_final":false}]}),
                ),
            ];
            for (bytes, response) in frames {
                assert_eq!(ws.next().await.unwrap().unwrap(), Message::Binary(bytes));
                ws.send(Message::Text(response.to_string())).await.unwrap();
            }
            assert_eq!(
                ws.next().await.unwrap().unwrap(),
                Message::Text(String::new())
            );
            let final_text = json!({"tokens":[{"text":" finished","is_final":true},{"text":"<fin>","is_final":true}],"finished":true});
            ws.send(Message::Text(final_text.to_string()))
                .await
                .unwrap();
        });
        let plan = StreamingPlan {
            backend: StreamingBackend::Soniox,
            key: "fake-key".into(),
            auto: false,
            url: Some(url),
            model: Some("fixture-model".into()),
        };
        let (tx, rx) = mpsc::channel(2);
        let (preview, mut updates) = watch::channel(None);
        let work = tokio::spawn(stream_soniox(plan, rx, preview));
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            for (samples, text) in [(vec![1, -1], "inter"), (vec![2], "first next")] {
                tx.send(samples).await.unwrap();
                updates.changed().await.unwrap();
                assert_eq!(updates.borrow_and_update().as_deref(), Some(text));
                assert!(!work.is_finished());
            }
            drop(tx);
            assert_eq!(work.await.unwrap().unwrap(), "first finished");
            provider.await.unwrap();
        })
        .await
        .unwrap();
    }
}
