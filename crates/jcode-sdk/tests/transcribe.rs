#![cfg(unix)]

use base64::{Engine, engine::general_purpose::STANDARD};
use jcode_harness_api::{
    API_VERSION_MAJOR, ApiEvent, ApiRequest, ClientFrame, ErrorCode, MAX_TRANSCRIBE_WAV_BYTES,
    ServerFrame, TRANSCRIBE_CAPABILITY, TRANSCRIBE_STREAM_CAPABILITY, TranscribeOp,
    TranscriptStream, read_frame, write_frame,
};
use jcode_sdk::{ConnectOptions, ErrorKind, JcodeClient, Transport};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

struct PairTransport(UnixStream);
impl Transport for PairTransport {
    fn split(
        self: Box<Self>,
    ) -> jcode_sdk::Result<(Box<dyn BufRead + Send>, Box<dyn Write + Send>)> {
        let writer = self.0.try_clone().unwrap();
        Ok((Box::new(BufReader::new(self.0)), Box::new(writer)))
    }
}

/// A scripted bridge. It answers each transcription with the next event, and a
/// `Ping` ends it, handing back every request it saw before that.
fn bridge(
    capabilities: Vec<String>,
    answers: Vec<ApiEvent>,
) -> (JcodeClient, std::thread::JoinHandle<Vec<ApiRequest>>) {
    let (ours, theirs) = UnixStream::pair().unwrap();
    let server = std::thread::spawn(move || {
        let mut reader = BufReader::new(theirs.try_clone().unwrap());
        let mut writer = theirs;
        let hello: ClientFrame = read_frame(&mut reader).unwrap();
        let ok = ApiEvent::HelloOk {
            runtime_identity: None,
            version: API_VERSION_MAJOR,
            server: "fake".into(),
            capabilities,
        };
        write_frame(&mut writer, &ServerFrame::reply(hello.id, ok)).unwrap();
        let mut seen = Vec::new();
        let mut answers = answers.into_iter();
        let mut last_id = hello.id;
        while let Ok(frame) = read_frame::<_, ClientFrame>(&mut reader) {
            assert!(frame.id > last_id);
            last_id = frame.id;
            if matches!(frame.request, ApiRequest::Ping) {
                write_frame(&mut writer, &ServerFrame::reply(frame.id, ApiEvent::Pong)).unwrap();
                break;
            }
            seen.push(frame.request);
            let answer = answers.next().expect("one answer per request");
            if matches!(answer, ApiEvent::TranscriptStream(_)) {
                write_frame(&mut writer, &ServerFrame::reply(99_999, answer.clone())).unwrap();
                write_frame(&mut writer, &ServerFrame::event(answer.clone())).unwrap();
            }
            let live = matches!(answer, ApiEvent::TranscriptStream(_));
            write_frame(&mut writer, &ServerFrame::reply(frame.id, answer)).unwrap();
            if live {
                // The request no longer has a waiter, as after a timeout.
                let late = ApiEvent::Error {
                    code: ErrorCode::InvalidRequest,
                    message: "late dictation failure".into(),
                };
                write_frame(&mut writer, &ServerFrame::reply(frame.id, late)).unwrap();
            }
        }
        seen
    });
    let client = JcodeClient::connect_with(
        Box::new(PairTransport(ours)),
        ConnectOptions {
            request_timeout: Some(Duration::from_secs(5)),
            ensure_runtime: false,
            ..Default::default()
        },
    )
    .unwrap();
    (client, server)
}

#[test]
fn a_late_upload_error_is_private_but_a_turn_error_still_reaches_the_subscriber() {
    let error = |message: &str| ApiEvent::Error {
        code: ErrorCode::InvalidRequest,
        message: message.into(),
    };
    let (client, server) = bridge(vec![], vec![error("voice"), error("turn")]);
    let events = client.events(Some("chat"));
    client
        .notify(ApiRequest::TranscribeAudio {
            wav: "AA==".into(),
            language: None,
        })
        .unwrap();
    client.send_message("chat", "test", vec![], None).unwrap();
    client.ping().unwrap();
    assert_eq!(server.join().unwrap().len(), 2);
    assert_eq!(
        events.next_timeout(Duration::from_millis(50)),
        Some(error("turn"))
    );
    assert!(events.next_timeout(Duration::from_millis(25)).is_none());
}

#[test]
fn an_old_daemon_is_refused_before_any_audio_is_sent() {
    let (client, server) = bridge(vec!["sessions".into()], vec![]);
    let error = client.transcribe_audio(vec![1; 64], None).unwrap_err();
    assert_eq!(error.kind, ErrorKind::UnsupportedCapability);
    assert_eq!(
        client.transcribe_stream_start().unwrap_err().kind,
        ErrorKind::UnsupportedCapability
    );
    client.ping().unwrap();
    assert!(server.join().unwrap().is_empty());
}

#[test]
fn a_recording_goes_out_as_base64_and_the_transcript_comes_back() {
    let (client, server) = bridge(
        vec![TRANSCRIBE_CAPABILITY.into()],
        vec![
            ApiEvent::AudioTranscript {
                text: "hello there".into(),
            },
            ApiEvent::Error {
                code: ErrorCode::TranscriptionNotConfigured,
                message: "no key".into(),
            },
        ],
    );
    let text = client
        .transcribe_audio(vec![1, 2, 3, 4], Some("en"))
        .unwrap();
    assert_eq!(text, "hello there");
    let error = client.transcribe_audio(vec![5], None).unwrap_err();
    assert_eq!(
        error.kind,
        ErrorKind::Harness(ErrorCode::TranscriptionNotConfigured)
    );
    assert_eq!(error.code(), "transcription_not_configured");
    client.ping().unwrap();
    let seen = server.join().unwrap();
    let ApiRequest::TranscribeAudio { wav, language } = &seen[0] else {
        panic!("expected transcribe_audio, got {:?}", seen[0]);
    };
    assert_eq!(STANDARD.decode(wav).unwrap(), [1, 2, 3, 4]);
    assert_eq!(language.as_deref(), Some("en"));
}

#[test]
fn an_oversized_recording_never_leaves_the_client() {
    let (client, server) = bridge(vec![TRANSCRIBE_CAPABILITY.into()], vec![]);
    let error = client
        .transcribe_audio(vec![0; MAX_TRANSCRIBE_WAV_BYTES + 1], None)
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Harness(ErrorCode::AudioTooLarge));
    client.ping().unwrap();
    assert!(server.join().unwrap().is_empty());
}

fn live_reply(stream_id: u64, finished: bool, text: Option<&str>) -> ApiEvent {
    ApiEvent::TranscriptStream(TranscriptStream {
        stream_id,
        finished,
        text: text.map(str::to_string),
    })
}

#[test]
fn streaming_is_private_correlated_pcm16le_and_complete_revisions() {
    let interim = live_reply(2, false, Some("private preview"));
    assert!(!format!("{interim:?}").contains("private preview"));
    let (client, server) = bridge(
        vec![TRANSCRIBE_STREAM_CAPABILITY.into()],
        vec![
            live_reply(2, false, None),
            interim,
            live_reply(2, false, None),
            live_reply(2, false, Some("")),
            live_reply(2, true, Some("final only")),
        ],
    );
    let events = client.events(None);
    let mut stream = client.transcribe_stream_start().unwrap();
    assert_eq!(stream.push(&[]).unwrap_err().kind, ErrorKind::InvalidOption);
    assert_eq!(
        stream.push(&vec![0; 16_001]).unwrap_err().kind,
        ErrorKind::InvalidOption
    );
    assert_eq!(
        stream.push(&[1, -1, -32768, 32767]).unwrap().as_deref(),
        Some("private preview")
    );
    assert_eq!(stream.poll().unwrap(), None);
    assert_eq!(stream.poll().unwrap().as_deref(), Some(""));
    assert_eq!(stream.finish().unwrap(), "final only");
    client.ping().unwrap();
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 5);
    let ApiRequest::TranscribeStream(push) = &requests[1] else {
        panic!("expected PCM")
    };
    let pcm = push.pcm.as_ref().unwrap();
    assert_eq!(
        STANDARD.decode(pcm).unwrap(),
        [1, 0, 255, 255, 0, 128, 255, 127]
    );
    assert!(!format!("{requests:?}").contains(pcm));
    assert!(events.next_timeout(Duration::from_millis(25)).is_none());
}

#[test]
fn cancelled_or_dropped_handles_release_only_their_recording() {
    let (client, server) = bridge(
        vec![TRANSCRIBE_STREAM_CAPABILITY.into()],
        vec![
            live_reply(2, false, None),
            live_reply(2, false, None),
            live_reply(5, false, None),
            live_reply(5, false, None),
        ],
    );
    client.transcribe_stream_start().unwrap().cancel().unwrap();
    drop(client.transcribe_stream_start().unwrap());
    client.ping().unwrap();
    let ops: Vec<_> = server
        .join()
        .unwrap()
        .into_iter()
        .map(|r| match r {
            ApiRequest::TranscribeStream(op) => (op.stream_id, op.op),
            _ => panic!("unexpected request"),
        })
        .collect();
    assert_eq!(
        ops,
        [
            (2, TranscribeOp::Start),
            (2, TranscribeOp::Cancel),
            (5, TranscribeOp::Start),
            (5, TranscribeOp::Cancel)
        ]
    );
}

#[test]
fn a_mismatched_or_premature_final_is_never_returned() {
    for wrong in [
        live_reply(3, false, Some("wrong stream")),
        live_reply(2, true, Some("too early")),
    ] {
        let (client, server) = bridge(
            vec![TRANSCRIBE_STREAM_CAPABILITY.into()],
            vec![
                live_reply(2, false, None),
                wrong,
                live_reply(2, false, None),
            ],
        );
        let mut stream = client.transcribe_stream_start().unwrap();
        assert_eq!(
            stream.push(&[1]).unwrap_err().kind,
            ErrorKind::UnexpectedReply
        );
        drop(stream);
        client.ping().unwrap();
        assert_eq!(server.join().unwrap().len(), 3);
    }
}
