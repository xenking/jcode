use super::*;

fn solid_png(rgb: [u8; 3], side: u32) -> Vec<u8> {
    use std::io::Write as _;
    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = !0u32;
        for &b in bytes {
            crc ^= u32::from(b);
            for _ in 0..8 {
                crc = if crc & 1 == 1 {
                    0xEDB8_8320 ^ (crc >> 1)
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }
    fn chunk(out: &mut Vec<u8>, kind: &[u8], data: &[u8]) {
        out.extend((data.len() as u32).to_be_bytes());
        let mut body = kind.to_vec();
        body.extend(data);
        out.extend(&body);
        out.extend(crc32(&body).to_be_bytes());
    }
    let mut ihdr = side.to_be_bytes().to_vec();
    ihdr.extend(side.to_be_bytes());
    ihdr.extend([8, 2, 0, 0, 0]);
    let mut row = vec![0];
    row.extend(rgb.repeat(side as usize));
    let raw = row.repeat(side as usize);
    let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    z.write_all(&raw).unwrap();
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    chunk(&mut png, b"IHDR", &ihdr);
    chunk(&mut png, b"IDAT", &z.finish().unwrap());
    chunk(&mut png, b"IEND", &[]);
    png
}

/// Live: `JCODE_CURSOR_LIVE_MODEL=grok-4.6 cargo test -p jcode-provider-cursor-runtime
/// --lib live_cursor_model_sees_the_attached_image -- --ignored --nocapture`
#[tokio::test]
#[ignore = "needs a logged-in Cursor account"]
async fn live_cursor_model_sees_the_attached_image() {
    use base64::Engine as _;
    let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();
    let png = solid_png([220, 20, 20], 64);
    let message = Message::user_with_images(
        "What single colour fills the attached image? Answer with one word.",
        vec![(
            "image/png".into(),
            base64::engine::general_purpose::STANDARD.encode(png),
        )],
    );
    let prompt = build_cli_prompt("", &[message]);
    assert_eq!(prompt.images.len(), 1);
    let model = jcode_env::var("JCODE_CURSOR_LIVE_MODEL").unwrap_or("composer-2.5".into());
    let (tx, mut rx) = mpsc::channel(256);
    let (_tool_tx, tool_rx) = mpsc::channel(1);
    let run = run_native_text_command(
        reqwest::Client::new(),
        tx,
        &prompt.text,
        &prompt.images,
        &model,
        None,
        &[],
        None,
        None,
        "live-image",
        &[],
        "",
        tool_rx,
    );
    let collect = async {
        let mut text = String::new();
        while let Some(event) = rx.recv().await {
            match event {
                Ok(StreamEvent::TextDelta(delta)) => text.push_str(&delta),
                Ok(StreamEvent::MessageEnd { .. }) => break,
                Err(err) => panic!("stream error: {err:#}"),
                _ => {}
            }
        }
        text
    };
    let (result, text) = tokio::join!(run, collect);
    result.unwrap();
    println!("{model} answered: {text}");
    assert!(text.to_lowercase().contains("red"), "{text}");
}
