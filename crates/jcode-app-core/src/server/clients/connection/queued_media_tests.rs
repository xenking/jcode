use super::super::queued_media::Markers;
use super::{Mode, SoftInterruptMessage, SoftInterruptSource, message};

fn join_queued_media(prompts: &[SoftInterruptMessage]) -> (String, Vec<(String, String)>) {
    Markers::get().unwrap().join_queued_media(prompts)
}

fn media_prompt(text: &str, files: &[(&str, &str)]) -> SoftInterruptMessage {
    let mut prompt = message(text, Mode::AfterYield, SoftInterruptSource::User);
    prompt.images = files
        .iter()
        .map(|&(mime, data)| (mime.into(), data.into()))
        .collect();
    prompt
}

#[test]
fn queued_media_video_does_not_consume_an_image_number() {
    use crate::message::{ContentBlock, Role};

    let video = media_prompt("[video 1]", &[("video/mp4", "clip")]);
    let image = media_prompt("Look at [#image 1]", &[("image/png", "photo")]);
    let (text, media) = join_queued_media(&[video, image]);
    assert_eq!(text, "[video 1]\n\nLook at [#image 1]");
    assert_eq!(
        media,
        [
            ("video/mp4".into(), "clip".into()),
            ("image/png".into(), "photo".into())
        ]
    );
    let mut session = crate::session::Session::create(None, None);
    let mut blocks: Vec<_> = media
        .into_iter()
        .map(|(mime, bytes)| ContentBlock::attachment(mime, bytes))
        .collect();
    blocks.push(ContentBlock::Text {
        text,
        cache_control: None,
    });
    session.add_message(Role::User, blocks);
    let id = session.session_images()[0].image_id.clone();
    let messages = session.messages_for_provider();
    assert!(matches!(
        &session.message_at(0).unwrap().content[..],
        [ContentBlock::Video { .. }, ContentBlock::Image { .. }, ContentBlock::Text {text, ..}]
            if text == &format!("[video 1]\n\nLook at [#{id}]")
    ));
    assert!(matches!(
        &messages[0].content[..],
        [ContentBlock::Text {text: first, ..}, ContentBlock::Video {data: clip, ..},
         ContentBlock::Text {text: second, ..}, ContentBlock::Image {data: photo, ..}]
            if first == "[video 1]" && clip == "clip"
                && second == &format!("\n\nLook at [#{id}]") && photo == "photo"
    ));
}

#[test]
fn queued_media_keep_each_caption_and_id_on_anthropic_after_delivery_rename() {
    use crate::message::{ContentBlock, Role};
    use jcode_provider_anthropic::ApiContentBlock::{Image, Text};

    let (text, media) = join_queued_media(&[
        media_prompt("One [#image 1]", &[("image/png", "YQ==")]),
        media_prompt("Two [image 1] after", &[("image/png", "Yg==")]),
    ]);
    let mut session = crate::session::Session::create(None, None);
    let mut blocks: Vec<_> = media
        .into_iter()
        .map(|(mime, data)| ContentBlock::attachment(mime, data))
        .collect();
    blocks.push(ContentBlock::Text {
        text,
        cache_control: None,
    });
    session.add_message(Role::User, blocks);
    let before = session.messages_for_provider();
    session.rename_last_message("queued:pair".into());
    let ids = session.session_images();
    let request = session.messages_for_provider();
    assert_ne!(before[0].content[0], request[0].content[0]);
    let wire = jcode_provider_anthropic::format_messages(&request, false);
    assert!(matches!(&wire[0].content[..],
        [Text { text: a, .. }, Image { source: first, .. }, Text {text: b, ..}, Image {source: second, ..}, Text {text: tail, ..}]
            if a == &format!("One [#{}]", ids[0].image_id) && first.data == "YQ=="
                && b == &format!("\n\nTwo [#{}]", ids[1].image_id) && second.data == "Yg==" && tail == " after"
    ));
}

#[test]
fn queued_media_offsets_mixed_batches_once_and_preserves_payload_order() {
    let prompts = [
        media_prompt(
            "[#image 1] [video 1]",
            &[("image/png", "a"), ("video/mp4", "b")],
        ),
        media_prompt("No attachments: [#image 1] [video 1]", &[]),
        media_prompt(
            "[video 1] [#image 2] → [#image 1] [#image 1] [video 2]",
            &[
                ("video/webm", "c"),
                ("image/webp", "d"),
                ("image/jpeg", "e"),
                ("video/mp4", "f"),
            ],
        ),
        media_prompt(
            "[image 1] [image 2]",
            &[("image/png", "g"), ("image/png", "h")],
        ),
    ];
    let (text, media) = join_queued_media(&prompts);
    assert_eq!(
        text,
        "[#image 1] [video 1]\n\nNo attachments: [#image 1] [video 1]\n\n[video 2] [#image 3] → [#image 2] [#image 2] [video 3]\n\n[image 4] [image 5]"
    );
    assert!(media.iter().eq(prompts.iter().flat_map(|p| &p.images)));
}

#[test]
fn queued_media_converts_tui_slots_without_rewriting_unrelated_text() {
    let prompts = [
        media_prompt("[video 1]", &[("video/mp4", "a")]),
        media_prompt(
            "[video 1] [image 2] [image 3] [video 4] [image 0] [image 04] [image 9] [#image 0] [#image 9] [#paste 1] [#img_abc] [video 184467440737095516160]",
            &[
                ("video/mp4", "b"),
                ("image/jpeg", "c"),
                ("image/webp", "d"),
                ("video/webm", "e"),
            ],
        ),
    ];
    assert_eq!(
        join_queued_media(&prompts).0,
        "[video 1]\n\n[video 2] [image 1] [image 2] [video 3] [image 0] [image 04] [image 9] [#image 0] [#image 9] [#paste 1] [#img_abc] [video 184467440737095516160]"
    );
}

#[test]
fn queued_media_accepts_plain_per_kind_markers_from_older_clients() {
    let prompts = [
        media_prompt("[image 1]", &[("image/png", "a")]),
        media_prompt(
            "[video 1] [image 1] [image 2]",
            &[("video/mp4", "b"), ("image/jpeg", "c"), ("image/webp", "d")],
        ),
    ];
    assert_eq!(
        join_queued_media(&prompts).0,
        "[image 1]\n\n[video 1] [image 2] [image 3]"
    );
}

#[test]
fn queued_media_switches_between_wire_slots_and_desktop_numbers_per_prompt() {
    let prompts = [
        media_prompt(
            "[video 1] [image 2]",
            &[("video/mp4", "a"), ("image/png", "b")],
        ),
        media_prompt(
            "[#image 1] [video 1]",
            &[("video/mp4", "c"), ("image/png", "d")],
        ),
        media_prompt(
            "[image 1] [video 2]",
            &[("image/png", "e"), ("video/mp4", "f")],
        ),
    ];
    let (text, media) = join_queued_media(&prompts);
    assert_eq!(
        text,
        "[video 1] [image 1]\n\n[#image 2] [video 2]\n\n[image 3] [video 3]"
    );
    assert!(media.iter().eq(prompts.iter().flat_map(|p| &p.images)));
}
