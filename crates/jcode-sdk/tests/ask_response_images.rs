#![cfg(unix)]

use jcode_harness_api::{
    API_VERSION_MAJOR, ApiEvent, ApiRequest, AskAnswer, AskResponse, AttachedReply, Attachment,
    ClientFrame, REPLY_ATTACHMENTS_CAPABILITY, ReplyAttachment, ReplyTarget, ServerFrame,
    read_frame, write_frame,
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

#[test]
fn reply_attachment_limits_include_every_target_and_never_allow_paths() {
    let file = |size: u64| ReplyAttachment {
        target: ReplyTarget::Other { question: 1 },
        file: Attachment::File {
            name: "payload.bin".into(),
            mime: "application/octet-stream".into(),
            size,
            data: Some("A".repeat(size.div_ceil(3) as usize * 4)),
            path: None,
        },
    };
    let limit = 10 * 1024 * 1024;
    assert!(ReplyAttachment::validate_batch(&[file(limit + 1)]).is_err());
    let mut files = vec![file(limit), file(limit)];
    files[1].target = ReplyTarget::Comment {
        question: 2,
        option: "B".into(),
    };
    assert!(ReplyAttachment::validate_batch(&files).is_ok());
    files.push(file(1));
    assert!(ReplyAttachment::validate_batch(&files).is_err());
    let mut local = file(3);
    if let Attachment::File { path, .. } = &mut local.file {
        *path = Some("local.txt".into());
    }
    assert!(ReplyAttachment::validate_batch(&[local]).is_err());
}

#[test]
fn ask_images_require_server_capability_before_any_socket_write() {
    for supported in [false, true] {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || {
            let mut reader = BufReader::new(theirs.try_clone().unwrap());
            let mut writer = theirs;
            let hello: ClientFrame = read_frame(&mut reader).unwrap();
            write_frame(
                &mut writer,
                &ServerFrame::reply(
                    hello.id,
                    ApiEvent::HelloOk {
                        runtime_identity: None,
                        version: API_VERSION_MAJOR,
                        server: "fake".into(),
                        capabilities: if supported {
                            vec![
                                "ask_response_images".into(),
                                REPLY_ATTACHMENTS_CAPABILITY.into(),
                            ]
                        } else {
                            vec![]
                        },
                    },
                ),
            )
            .unwrap();
            if supported {
                for kind in ["ask", "applet"] {
                    let frame: ClientFrame = read_frame(&mut reader).unwrap();
                    assert!(!format!("{:?}", frame.request).contains("YWJj"));
                    let ApiRequest::ReplyWithAttachments {
                        session_id,
                        reply,
                        attachments,
                    } = frame.request
                    else {
                        panic!("expected a file reply");
                    };
                    assert_eq!(session_id, "s");
                    assert_eq!(attachments.len(), 1);
                    assert!(
                        matches!(&attachments[0].file, Attachment::File {data: Some(b), path:None, ..} if b == "YWJj")
                    );
                    match *reply {
                        AttachedReply::Ask { request_id, .. } => {
                            assert_eq!((kind, request_id.as_str()), ("ask", "r"));
                            assert!(matches!(
                                &attachments[0].target,
                                ReplyTarget::Other { question: 1 }
                            ));
                        }
                        AttachedReply::Applet {
                            instance,
                            revision,
                            state,
                            ..
                        } => {
                            assert_eq!((kind, instance.as_str(), revision), ("applet", "card", 3));
                            assert_eq!(state["notes"], "[#file 1]");
                            assert!(
                                matches!(&attachments[0].target, ReplyTarget::Field {bind} if bind == "notes")
                            );
                        }
                    }
                    write_frame(&mut writer, &ServerFrame::reply(frame.id, ApiEvent::Ok)).unwrap();
                }
            }
            let request: ClientFrame = read_frame(&mut reader).unwrap();
            let ApiRequest::AskResponse { response, .. } = request.request else {
                panic!("expected ask response")
            };
            let answer = &response.answers.unwrap()[0];
            if supported {
                assert_eq!(answer.other_images[0], ("image/png".into(), "YWJj".into()));
                assert_eq!(
                    answer.comment_images["B"][0],
                    ("image/jpeg".into(), "ZGVm".into())
                );
            } else {
                assert!(
                    answer.other_images.is_empty() && answer.comment_images.is_empty(),
                    "image response was sent to old server"
                );
                assert_eq!(answer.other.as_deref(), Some("text only"));
            }
            write_frame(&mut writer, &ServerFrame::reply(request.id, ApiEvent::Ok)).unwrap();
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
        let image_answer = AskResponse {
            fields: None,
            revision: None,
            answers: Some(vec![AskAnswer {
                selected: vec!["B".into()],
                other_images: vec![("image/png".into(), "YWJj".into())],
                comment_images: [("B".into(), vec![("image/jpeg".into(), "ZGVm".into())])]
                    .into_iter()
                    .collect(),
                ..Default::default()
            }]),
        };
        let mut part = ReplyAttachment {
            target: ReplyTarget::Other { question: 1 },
            file: Attachment::File {
                name: "details.txt".into(),
                mime: "text/plain".into(),
                size: 3,
                data: Some("YWJj".into()),
                path: None,
            },
        };
        let reply = AskResponse {
            fields: None,
            revision: None,
            answers: Some(vec![AskAnswer {
                other: Some("[#file 1]".into()),
                ..Default::default()
            }]),
        };
        let oversized = client
            .respond_to_ask_with_attachments("s", "r", reply.clone(), vec![part.clone(); 9])
            .unwrap_err();
        assert_eq!(
            oversized.kind,
            if supported {
                ErrorKind::InvalidOption
            } else {
                ErrorKind::UnsupportedCapability
            }
        );
        let ask = client.respond_to_ask_with_attachments("s", "r", reply, vec![part.clone()]);
        part.target = ReplyTarget::Field {
            bind: "notes".into(),
        };
        let form = client.applet_action_with_attachments(
            "s",
            "card",
            3,
            jcode_applet_types::Action::new("send"),
            serde_json::json!({"notes":"[#file 1]"}),
            Some("ok".into()),
            vec![part],
        );
        if supported {
            ask.unwrap();
            form.unwrap();
            client.respond_to_ask("s", "r", image_answer).unwrap();
        } else {
            assert_eq!(ask.unwrap_err().kind, ErrorKind::UnsupportedCapability);
            assert_eq!(form.unwrap_err().kind, ErrorKind::UnsupportedCapability);
            let error = client
                .respond_to_ask("s", "r", image_answer.clone())
                .unwrap_err();
            assert_eq!(error.kind, ErrorKind::UnsupportedCapability);
            let comment_only = AskResponse {
                fields: None,
                revision: None,
                answers: Some(vec![AskAnswer {
                    comment_images: [("B".into(), vec![("image/jpeg".into(), "ZGVm".into())])]
                        .into_iter()
                        .collect(),
                    ..Default::default()
                }]),
            };
            assert_eq!(
                client
                    .respond_to_ask("s", "r", comment_only)
                    .unwrap_err()
                    .kind,
                ErrorKind::UnsupportedCapability
            );
            let error = client
                .request(ApiRequest::AskResponse {
                    session_id: "s".into(),
                    request_id: "r".into(),
                    response: image_answer,
                })
                .unwrap_err();
            assert_eq!(error.kind, ErrorKind::UnsupportedCapability);
            client
                .respond_to_ask_with_attachments(
                    "s",
                    "r",
                    AskResponse {
                        fields: None,
                        revision: None,
                        answers: Some(vec![AskAnswer {
                            other: Some("text only".into()),
                            ..Default::default()
                        }]),
                    },
                    Vec::new(),
                )
                .unwrap();
        }
        server.join().unwrap();
    }
}
