use super::{MAX_FILE_BYTES, MAX_INLINE_TEXT_BYTES, reply};
use crate::message::{ContentBlock, Role};
use crate::session::Session;
use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use jcode_session_types::{
    AskRecord, HistoryAttachment, StoredAttachment, StoredDisplayRole, StoredMessage,
};
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::Path;

pub(crate) fn chunk(session: &Session, selector: &str, offset: usize) -> Result<(usize, String)> {
    ensure!(selector.len() <= 8192 && offset.is_multiple_of(4));
    let (owner, row_id, source): (String, String, HistoryAttachment<'_>) =
        serde_json::from_str(selector)?;
    ensure!(
        owner == session.id()
            && Path::new(&owner)
                .file_name()
                .is_some_and(|name| name == owner.as_str())
            && !row_id.is_empty()
    );
    let (index, row) = session
        .history_row_origin(&row_id)
        .context("missing history row")?;
    let stored = session
        .iter_messages()
        .nth(index)
        .context("missing stored message")?;
    ensure!(stored.role == Role::User);
    match source {
        HistoryAttachment::File(ordinal) => {
            ensure!(row == 0 && !stored.has_context_display_role() && ordinal > 0);
            let files = stored
                .attachment_data
                .as_ref()
                .context("missing attachments")?
                .items
                .iter()
                .filter(|it| matches!(it, StoredAttachment::File { .. }));
            let Some(
                item @ StoredAttachment::File {
                    name,
                    mime,
                    size,
                    path,
                },
            ) = files.clone().nth(ordinal - 1)
            else {
                anyhow::bail!("missing file")
            };
            ensure!(*size <= MAX_FILE_BYTES as u64);
            if let Some(path) = path {
                let path = Path::new(path);
                let root =
                    crate::session::session_path(session.id())?.with_extension("attachments");
                let name = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .context("missing attachment id")?;
                ensure!(
                    uuid::Uuid::parse_str(name)?.to_string() == name && root.join(name) == path
                );
                return read_file(path, Some(*size), offset);
            }
            ensure!(*size <= MAX_INLINE_TEXT_BYTES as u64 && !mime.starts_with("image/"));
            let header = format!("\n\n[Attachment: {name} ({mime}, {size} bytes)]\n");
            let occurrences = files.clone().filter(|part| *part == item).count();
            let occurrence = files.take(ordinal - 1).filter(|part| *part == item).count();
            let body = inline_text(stored, &header, *size as usize, occurrence, occurrences)?;
            read_chunk(Cursor::new(body), body.len(), offset)
        }
        HistoryAttachment::Reply(uri) => {
            let token = uri
                .strip_prefix(reply::PREFIX)
                .context("missing reply id")?;
            let marker = format!("{uri} (\"");
            ensure!(confirmed_reply(session, index, row, stored, &marker));
            read_file(&reply::resolve(session.id(), token)?, None, offset)
        }
    }
}

fn confirmed_reply(
    session: &Session,
    index: usize,
    row: usize,
    stored: &StoredMessage,
    marker: &str,
) -> bool {
    let answered = |ask: &AskRecord| {
        let response = &ask.response;
        response.answers.iter().flatten().any(|answer| {
            answer
                .other
                .iter()
                .chain(answer.comments.values())
                .any(|text| text.contains(marker))
        }) || response
            .fields
            .iter()
            .flat_map(|fields| fields.values())
            .filter_map(|value| value.as_str())
            .any(|text| text.contains(marker))
    };
    let applet = |text: &str| {
        text.contains("[applet action] instance ") && text.contains(&format!("] = {marker}"))
    };
    if row == 0 {
        if let Some(ask) = &stored.ask
            && ask.opened_by.is_some()
        {
            return answered(ask);
        }
        if matches!(
            stored.display_role,
            Some(StoredDisplayRole::AutomaticWake(_))
        ) {
            return stored
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::Text { text, .. } if applet(text)));
        }
    }
    let Some(ContentBlock::ToolResult {
        tool_use_id: call,
        content,
        is_error: None | Some(false),
    }) = stored
        .content
        .iter()
        .filter(|block| matches!(block, ContentBlock::ToolResult { .. }))
        .nth(row)
    else {
        return false;
    };
    let Some((name, input)) = session
        .iter_messages_before(index)
        .rev()
        .flat_map(|msg| msg.content.iter())
        .find_map(|block| match block {
            ContentBlock::ToolUse {
                id, name, input, ..
            } if id == call => Some((name, input)),
            _ => None,
        })
    else {
        return false;
    };
    let name = jcode_tool_types::resolve_tool_name(name);
    if jcode_session_types::is_ask_tool(name) {
        if input["action"] == "open" {
            return session
                .settled_open_ask(call)
                .is_ok_and(|record| record.as_deref().is_some_and(answered));
        }
        return stored.ask.as_deref().is_some_and(answered);
    }
    name == "applet" && applet(content)
}

fn inline_text<'a>(
    stored: &'a StoredMessage,
    header: &str,
    size: usize,
    occurrence: usize,
    occurrences: usize,
) -> Result<&'a [u8]> {
    let copied = stored
        .attachment_data
        .as_ref()
        .context("missing file metadata")?
        .display_content
        .matches(header)
        .count();
    let separator = format!("\n\n{}", crate::prompt::SWARM_USER_MESSAGE_REMINDER);
    let mut matches = stored
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text, .. } => Some(text.strip_suffix(&separator).unwrap_or(text)),
            _ => None,
        })
        .flat_map(|text| {
            text.match_indices(header)
                .map(move |(start, prefix)| &text[start + prefix.len()..])
        });
    ensure!(matches.clone().count() == copied + occurrences);
    matches
        .nth(copied + occurrence)
        .and_then(|text| text.get(..size))
        .filter(|text| !text.contains("[#img_"))
        .map(str::as_bytes)
        .context("missing inline data")
}

fn read_file(path: &Path, size: Option<u64>, offset: usize) -> Result<(usize, String)> {
    let dir = path.parent().context("missing attachment directory")?;
    ensure!(
        dir.parent().is_some_and(|parent| !parent.is_symlink())
            && dir.symlink_metadata()?.is_dir()
            && path.symlink_metadata()?.is_file()
    );
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    ensure!(metadata.is_file() && metadata.len() <= MAX_FILE_BYTES as u64);
    ensure!(size.is_none_or(|size| metadata.len() == size));
    #[cfg(unix)]
    ensure!(std::os::unix::fs::MetadataExt::nlink(&metadata) == 1);
    read_chunk(file, metadata.len() as usize, offset)
}

fn read_chunk(mut source: impl Read + Seek, size: usize, offset: usize) -> Result<(usize, String)> {
    let total = size.div_ceil(3) * 4;
    ensure!(offset <= total);
    let start = (offset / 4 * 3).min(size);
    source.seek(SeekFrom::Start(start as u64))?;
    let mut bytes = vec![0; (size - start).min(384 * 1024)];
    source.read_exact(&mut bytes)?;
    Ok((total, STANDARD.encode(bytes)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::test_sandbox::AuthTestSandbox;
    use jcode_session_types::{Attachment, MessageAttachments};

    fn rows(session: &Session) -> Vec<String> {
        crate::session::render_messages_and_images_with_ids(session, usize::MAX)
            .0
            .into_iter()
            .filter_map(|row| row.id)
            .collect()
    }

    fn key(session: &Session, row: &str, source: HistoryAttachment<'_>) -> String {
        serde_json::to_string(&(session.id(), row, source)).unwrap()
    }

    #[test]
    fn history_attachment_survives_reload_and_stays_in_its_own_message() {
        let _sandbox = AuthTestSandbox::new().unwrap();
        let mut session = Session::create_with_id("history-files".into(), None, None);
        let file = |name: &str, mime: &str, data: &[u8]| Attachment::File {
            name: name.into(),
            mime: mime.into(),
            size: data.len() as u64,
            data: Some(STANDARD.encode(data)),
            path: None,
        };
        let body = vec![42; 384 * 1024 + 5];
        let dir = crate::session::session_path(session.id())
            .unwrap()
            .with_extension("attachments");
        let prepared = crate::attachment::prepare(
            &dir,
            vec![
                Attachment::PastedText {
                    text: "one".into(),
                    anchor: Some(1),
                },
                file("notes.txt", "text/plain", b"abc"),
                file("notes.txt", "text/plain", b"def"),
                file("data.bin", "application/octet-stream", &body),
            ],
        )
        .unwrap();
        let display_content = "See [#paste 1] [#image 1] [#file 1]".to_string();
        let mut text = display_content.clone();
        prepared.apply_to(&mut text);
        session.add_message(
            Role::User,
            vec![ContentBlock::Text {
                text,
                cache_control: None,
            }],
        );
        session.set_last_message_attachments(MessageAttachments {
            display_content,
            items: prepared.items,
        });
        session.add_message(
            Role::User,
            vec![ContentBlock::Text {
                text: "Copied [#file 1]\n\n[Attachment: notes.txt (text/plain, 3 bytes)]\nabc"
                    .into(),
                cache_control: None,
            }],
        );
        let ids = rows(&session);
        session.save().unwrap();
        let session = Session::load(session.id()).unwrap();
        assert_eq!(ids, rows(&session));
        let query =
            |row: usize, file: usize| key(&session, &ids[row], HistoryAttachment::File(file));
        assert_eq!(chunk(&session, &query(0, 1), 0).unwrap().1, "YWJj");
        assert_eq!(chunk(&session, &query(0, 2), 0).unwrap().1, "ZGVm");
        assert!(chunk(&session, &query(0, 0), 0).is_err());
        assert!(chunk(&session, &query(1, 1), 0).is_err());
        let big = query(0, 3);
        let (total, mut data) = chunk(&session, &big, 0).unwrap();
        assert_eq!(data.len(), 512 * 1024);
        data.push_str(&chunk(&session, &big, data.len()).unwrap().1);
        assert_eq!(data.len(), total);
        assert_eq!(STANDARD.decode(data).unwrap(), body);
        for offset in [1, total + 4] {
            assert!(chunk(&session, &big, offset).is_err());
        }
        let other = Session::create_with_id("other-files".into(), None, None);
        assert!(chunk(&other, &big, 0).is_err());
        let saved = std::fs::read_dir(&dir)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        std::fs::remove_file(&saved).unwrap();
        #[cfg(unix)]
        {
            let target = dir.join("unrelated");
            std::fs::write(&target, &body).unwrap();
            std::os::unix::fs::symlink(target, saved).unwrap();
        }
        assert!(chunk(&session, &big, 0).is_err());
    }

    #[test]
    fn history_attachment_never_leaks_a_swarm_reminder_or_a_copied_file_header() {
        let _sandbox = AuthTestSandbox::new().unwrap();
        let mut session = Session::create_with_id("history-inline".into(), None, None);
        let body = "actual [#file 1] λ  \r\n";
        let display = format!(
            "literal [#file 1]\n\n[Attachment: notes.txt (text/plain, {} bytes)]\n{}",
            body.len(),
            "x".repeat(body.len())
        );
        let dir = crate::session::session_path(session.id())
            .unwrap()
            .with_extension("attachments");
        let prepared = crate::attachment::prepare(
            &dir,
            vec![Attachment::File {
                name: "notes.txt".into(),
                mime: "text/plain".into(),
                size: body.len() as u64,
                data: Some(STANDARD.encode(body)),
                path: None,
            }],
        )
        .unwrap();
        for (prompt, legacy) in [("old [#file 1]", true), (display.as_str(), false)] {
            let mut input = prompt.to_string();
            prepared.apply_to(&mut input);
            let text = if legacy {
                crate::prompt::with_swarm_user_message_reminder(&input, Some("swarm"))
            } else {
                crate::prompt::with_swarm_input_reminder(&input, Some("swarm"), true)
            };
            session.add_message(
                Role::User,
                vec![ContentBlock::Text {
                    text,
                    cache_control: None,
                }],
            );
            session.set_last_message_attachments(MessageAttachments {
                display_content: prompt.to_string(),
                items: prepared.items.clone(),
            });
        }
        session.save().unwrap();
        let session = Session::load(session.id()).unwrap();
        let ids = rows(&session);
        let get = |row: usize| {
            chunk(
                &session,
                &key(&session, &ids[row], HistoryAttachment::File(1)),
                0,
            )
        };
        assert!(
            get(0).is_err(),
            "the old body was truncated before the reminder"
        );
        assert_eq!(STANDARD.decode(get(1).unwrap().1).unwrap(), body.as_bytes());
        assert!(!dir.exists());
    }

    #[test]
    fn history_attachment_keeps_literal_image_markers_out_of_annotation_rewrites() {
        let _sandbox = AuthTestSandbox::new().unwrap();
        let mut session = Session::create_with_id("history-literal".into(), None, None);
        let dir = crate::session::session_path(session.id())
            .unwrap()
            .with_extension("attachments");
        let body = "repeat [#image 1], [image 1] and [#file 1]";
        let prepared = crate::attachment::prepare(
            &dir,
            vec![Attachment::File {
                name: "note.txt".into(),
                mime: "text/plain".into(),
                size: body.len() as u64,
                data: Some(STANDARD.encode(body)),
                path: None,
            }],
        )
        .unwrap();
        let display_content = "Read [#image 1] [#file 1]".to_string();
        let mut text = display_content.clone();
        prepared.apply_to(&mut text);
        assert!(text.ends_with(body) && !text.contains(dir.to_str().unwrap()));
        session.add_message(
            Role::User,
            vec![
                ContentBlock::Image {
                    media_type: "image/png".into(),
                    data: "YWJj".into(),
                },
                ContentBlock::Text {
                    text,
                    cache_control: None,
                },
            ],
        );
        session.set_last_message_attachments(MessageAttachments {
            display_content,
            items: prepared.items,
        });
        session.save().unwrap();
        let session = Session::load(session.id()).unwrap();
        let row = rows(&session).remove(0);
        let query = key(&session, &row, HistoryAttachment::File(1));
        assert_eq!(
            STANDARD
                .decode(chunk(&session, &query, 0).unwrap().1)
                .unwrap(),
            body.as_bytes()
        );
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
    }

    #[test]
    fn history_attachment_only_reads_the_confirmed_ask_or_applet_file() {
        let _sandbox = AuthTestSandbox::new().unwrap();
        let mut session = Session::create_with_id("history-reply".into(), None, None);
        let dir = crate::session::tool_result_dir(session.id()).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let uri = |n: u32| format!("session-file://{n:032}.txt");
        for n in [1, 2] {
            std::fs::write(dir.join(format!("reply-{n:032}.txt")), b"abc").unwrap();
        }
        let description = format!("{} (\"notes.txt\", 3 bytes)", uri(1));
        let mut ask = AskRecord::from_legacy("User answers:\n1. Which? -> yes\n").unwrap();
        ask.response.answers.as_mut().unwrap()[0]
            .comments
            .insert("yes".into(), description.clone());
        ask.opened_by = Some(jcode_session_types::AskOpener {
            client: "Desktop".into(),
            key: "review".into(),
        });
        session.add_client_ask_record(ask.clone());
        let action =
            format!("[applet action] instance `report`\nField \"note\" [#file 1] = {description}");
        for (name, call, text) in [
            ("applet", "form", action.as_str()),
            ("ask", "deferred", r#"{"request_id":"a","revision":0}"#),
            ("ask", "comment", "Accepted"),
        ] {
            let mut calls = Vec::new();
            let mut results = Vec::new();
            if call != "deferred" {
                calls.push(ContentBlock::ToolUse {
                    id: format!("{call}-failed"),
                    name: "read".into(),
                    input: serde_json::json!({}),
                    thought_signature: None,
                });
                results.push(ContentBlock::ToolResult {
                    tool_use_id: format!("{call}-failed"),
                    content: "Unavailable".into(),
                    is_error: Some(true),
                });
            }
            calls.push(ContentBlock::ToolUse {
                id: call.into(),
                name: name.into(),
                input: if call == "deferred" {
                    serde_json::json!({"action":"open"})
                } else {
                    serde_json::json!({})
                },
                thought_signature: None,
            });
            results.push(ContentBlock::ToolResult {
                tool_use_id: call.into(),
                content: text.into(),
                is_error: None,
            });
            session.add_message(Role::Assistant, calls);
            if call == "comment" {
                let mut record = ask.clone();
                record.opened_by = None;
                session.add_tool_result(results, 0, None, Some(Box::new(record)), None);
            } else {
                session.add_message(Role::User, results);
            }
        }
        crate::session::store_open_ask(session.id(), "deferred", &ask).unwrap();
        session.add_message(
            Role::User,
            vec![ContentBlock::Text {
                text: action,
                cache_control: None,
            }],
        );
        session.save().unwrap();
        let session = Session::load(session.id()).unwrap();
        let ids = rows(&session);
        assert_eq!(ids.len(), 7);
        for row in [&ids[1], &ids[4], &ids[6]] {
            let wrong = key(&session, row, HistoryAttachment::Reply(&uri(1)));
            assert!(chunk(&session, &wrong, 0).is_err());
        }
        for row in [&ids[0], &ids[2], &ids[3], &ids[5]] {
            let get = |uri: &str| {
                chunk(
                    &session,
                    &key(&session, row, HistoryAttachment::Reply(uri)),
                    0,
                )
            };
            assert_eq!(get(&uri(1)).unwrap().1, "YWJj");
            assert!(get(&uri(2)).is_err());
            assert!(get("session-file://../secret").is_err());
        }
    }
}
