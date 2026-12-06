use std::fs;
use std::process::{Child, Command, Stdio};
use std::time::Instant;

use jcode_harness_api::{
    ApiEvent, FileReferenceKind as Kind, FileReferencePreview as Preview,
    FileReferenceResolution as Resolution,
};
use jcode_sdk::{ConnectOptions, JcodeClient};
use serde_json::json;

use super::{Machine, WAIT, wait_for};

struct FakeProvider(Child);

impl Drop for FakeProvider {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn transcript_file_references_open_through_local_and_multiplexed_paired_clients() {
    let mut machine = Machine::new();
    if let Some(binary) = jcode_env::var_os("JCODE_FILE_REFERENCE_TEST_BINARY") {
        machine.binary = binary.into();
    }
    let root = machine.root.path().canonicalize().unwrap();
    let project = root.join("workspace");
    let outside = root.join("home/outside");
    let control = root.join("fixture");
    let duplicated = root.join("duplicated");
    for directory in [&project, &outside, &control, &duplicated] {
        fs::create_dir(directory).unwrap();
    }
    let note = outside.join("note.md");
    let image = outside.join("diagram.png");
    let other = duplicated.join("duplicate.md");
    let private = outside.join("unrelated.md");
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGNwaPj/HwAFggK/465+UQAAAABJRU5ErkJggg==";
    fs::write(&image, b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x06\x00\x00\x00\x1f\x15\xc4\x89\x00\x00\x00\x0dIDAT\x78\x9c\x63\x70\x68\xf8\xff\x1f\x00\x05\x82\x02\xbf\xe3\xae\x7e\x51\x00\x00\x00\x00IEND\xae\x42\x60\x82").unwrap();
    fs::write(&other, "outside duplicate").unwrap();
    fs::write(project.join("duplicate.md"), "workspace duplicate").unwrap();
    fs::write(&private, "not touched by this session").unwrap();
    let refs = [
        "note.md".to_owned(),
        "outside/note.md".to_owned(),
        "../home/outside/note.md".to_owned(),
        note.display().to_string(),
        "~/outside/note.md:2".to_owned(),
        "diagram.png".to_owned(),
        "outside/".to_owned(),
        "missing.md".to_owned(),
        "duplicate.md".to_owned(),
        private.display().to_string(),
    ];
    fs::write(
        control.join("file-references.json"),
        json!({
            "references": refs, "written": note, "image": image, "other": other,
        })
        .to_string(),
    )
    .unwrap();
    let port_file = control.join("port");
    let _provider = FakeProvider(
        Command::new("python3")
            .args([
                concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/fake_openai_server.py"),
                "0",
            ])
            .env_clear()
            .env("PATH", jcode_env::var_os("PATH").unwrap_or_default())
            .env("FAKE_PORT_FILE", &port_file)
            .env("FAKE_CONTROL_DIR", &control)
            .env("FAKE_LOG", control.join("provider.jsonl"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    wait_for(
        || fs::read_to_string(&port_file).is_ok_and(|port| !port.is_empty()),
        "the fake provider",
    );
    let provider_port = fs::read_to_string(&port_file).unwrap();
    machine.env.extend([
        ("JCODE_PROVIDER", "openai-compatible".into()),
        ("JCODE_MODEL", "fake-model".into()),
        ("JCODE_OPENAI_COMPAT_DEFAULT_MODEL", "fake-model".into()),
        ("OPENAI_COMPAT_API_KEY", "acceptance-only".into()),
        (
            "JCODE_OPENAI_COMPAT_API_BASE",
            format!("http://127.0.0.1:{provider_port}/v1"),
        ),
        ("JCODE_NON_INTERACTIVE", "1".into()),
    ]);
    let config = root.join("jcode/config.toml");
    let gateway = fs::read_to_string(&config).unwrap();
    fs::write(config, format!("{gateway}max_harness_connections = 1\n")).unwrap();
    machine.start();
    let local = machine.connect().unwrap();
    let session = local
        .create_session(Some(project.display().to_string()))
        .unwrap()
        .session_id;
    local.attach_session(&session).unwrap();
    let (origin, token) = machine.pair();
    let paired =
        || JcodeClient::connect_paired_harness(&origin, &token, ConnectOptions::default()).unwrap();
    let remote_transcript = paired();
    let remote_preview = paired();
    remote_transcript.attach_session(&session).unwrap();
    remote_preview.attach_session(&session).unwrap();
    eprintln!("Two attached paired SDK channels through a gateway with one WebSocket slot");

    let events = remote_transcript.events(Some(&session));
    local
        .send_message(&session, "[e2e:file-references]", vec![], Some(WAIT))
        .unwrap();
    let deadline = Instant::now() + WAIT;
    let mut text = String::new();
    loop {
        match events.next_timeout(deadline.saturating_duration_since(Instant::now())) {
            Some(ApiEvent::TextDelta { text: part, .. }) => text.push_str(&part),
            Some(ApiEvent::TextDone { .. })
                if refs.iter().all(|reference| text.contains(reference)) =>
            {
                break;
            }
            Some(event @ ApiEvent::Error { .. }) => panic!("fixture turn failed: {event:?}"),
            Some(_) => {}
            None => panic!(
                "timed out waiting for fixture turn. Provider: {}",
                fs::read_to_string(control.join("provider.jsonl"))
                    .unwrap_or_default()
                    .chars()
                    .take(500)
                    .collect::<String>()
            ),
        }
    }
    assert_eq!(fs::read_to_string(&note).unwrap(), "one\ntwo\n");
    for reference in &refs {
        assert!(
            text.contains(&format!("`{reference}`")),
            "Missing mention of {reference}: {text:?}"
        );
    }
    for (name, client) in [("local", &local), ("paired", &remote_preview)] {
        let legacy = client.read_file(&session, "note.md", None).unwrap_err();
        eprintln!("{name} old cwd-relative ReadFile: {legacy}");
    }
    let local_reply = local.resolve_file_references(&session, refs.to_vec());
    let paired_reply = remote_preview.resolve_file_references(&session, refs.to_vec());
    if local_reply.is_err() || paired_reply.is_err() {
        panic!(
            "verified local and paired targets required: local={local_reply:?}; paired={paired_reply:?}"
        );
    }
    let local_paths = local_reply.unwrap();
    assert_eq!(local_paths, paired_reply.unwrap());
    assert_eq!(
        &local_paths[7..],
        &[
            Resolution::Missing,
            Resolution::Ambiguous,
            Resolution::Missing
        ]
    );
    for (name, client) in [("local", &local), ("paired", &remote_preview)] {
        for (index, reference) in refs[..5].iter().enumerate() {
            let path = note.display().to_string();
            assert_eq!(
                local_paths[index],
                Resolution::Found {
                    path: path.clone(),
                    kind: Kind::Text,
                    line: (index == 4).then_some(2)
                }
            );
            assert_eq!(
                client.open_file_reference(&session, path).unwrap(),
                Preview::Text {
                    content: "one\ntwo\n".to_owned()
                }
            );
            eprintln!("{name}: {reference} opens the same two-line note");
        }
        assert_eq!(
            local_paths[5],
            Resolution::Found {
                path: image.display().to_string(),
                kind: Kind::Image,
                line: None
            }
        );
        assert_eq!(
            client
                .open_file_reference(&session, image.display().to_string())
                .unwrap(),
            Preview::Image {
                media_type: "image/png".into(),
                data: png.into()
            }
        );
        assert_eq!(
            local_paths[6],
            Resolution::Found {
                path: outside.display().to_string(),
                kind: Kind::Directory,
                line: None
            }
        );
        let Preview::Directory {
            entries,
            truncated: false,
        } = client
            .open_file_reference(&session, outside.display().to_string())
            .unwrap()
        else {
            panic!("expected a directory")
        };
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.path.as_str())
                .collect::<Vec<_>>(),
            ["diagram.png", "note.md"]
        );
        assert!(
            client
                .open_file_reference(&session, private.display().to_string())
                .is_err()
        );
        eprintln!(
            "{name}: image bytes and restricted directory listing match; missing and ambiguous mentions are not links"
        );
    }
    fs::remove_file(&note).unwrap();
    let gone = remote_preview
        .open_file_reference(&session, note.display().to_string())
        .unwrap_err();
    assert!(
        gone.message.contains("no longer available") && !gone.message.contains("os error"),
        "{gone}"
    );
}
