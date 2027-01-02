use crate::protocol::{AskQuestion, AskResponse, ReplyAttachment, ReplyTarget};
use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use jcode_applet_types::{Action, Node, NodeKind, form};
use jcode_session_types::Attachment;
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};
use tempfile::TempPath;

pub(crate) const PREFIX: &str = "session-file://";

fn valid_suffix(ext: &str) -> bool {
    (1..=12).contains(&ext.len()) && ext.bytes().all(|c| c.is_ascii_alphanumeric())
}

fn directory(session: &str) -> Result<PathBuf> {
    let dir = crate::session::tool_result_dir(session)?;
    ensure!(
        dir.parent().is_some_and(|p| !p.is_symlink()),
        "Invalid result directory"
    );
    Ok(dir)
}

pub(crate) fn resolve(session: &str, token: &str) -> Result<PathBuf> {
    let (key, ext) = token.split_once('.').context("Invalid reply file")?;
    ensure!(
        key.len() == 32 && key.bytes().all(|c| c.is_ascii_alphanumeric()) && valid_suffix(ext),
        "Invalid reply file"
    );
    let dir = directory(session)?;
    let path = dir.join(format!("reply-{token}"));
    ensure!(
        dir.symlink_metadata().is_ok_and(|m| m.is_dir())
            && path
                .symlink_metadata()
                .is_ok_and(|m| m.is_file() && m.len() <= super::MAX_FILE_BYTES as u64),
        "Reply file unavailable"
    );
    Ok(path)
}

struct Part {
    target: ReplyTarget,
    marker: String,
    description: String,
    path: TempPath,
    image: Option<(String, String)>,
}

pub(crate) struct Files(Vec<Part>);

impl Files {
    pub(crate) async fn prepare(session: &str, files: Vec<ReplyAttachment>) -> Result<Self> {
        let session = session.to_owned();
        tokio::task::spawn_blocking(move || Self::stage(&session, files)).await?
    }

    fn stage(session: &str, files: Vec<ReplyAttachment>) -> Result<Self> {
        ReplyAttachment::validate_batch(&files).map_err(anyhow::Error::msg)?;
        let dir = directory(session)?;
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.recursive(true).create(&dir)?;
        ensure!(
            dir.symlink_metadata()?.is_dir(),
            "Invalid attachment directory"
        );
        let mut parts: Vec<Part> = Vec::new();
        for part in files {
            let Attachment::File {
                name,
                mime,
                size,
                data: Some(data),
                path: None,
            } = part.file
            else {
                anyhow::bail!("Expected file bytes");
            };
            let bytes = STANDARD.decode(&data)?;
            ensure!(bytes.len() as u64 == size, "Incorrect attachment size");
            let image = if crate::image_normalize::is_provider_media_type(&mime) {
                ensure!(
                    crate::image_normalize::sniff_provider_media_type(&bytes)
                        == Some(mime.as_str()),
                    "Incorrect image type"
                );
                Some((mime.clone(), data))
            } else {
                None
            };
            let ext = match mime.as_str() {
                "image/png" => "png",
                "image/jpeg" => "jpg",
                "image/gif" => "gif",
                "image/webp" => "webp",
                "application/pdf" => "pdf",
                _ => Path::new(&name)
                    .extension()
                    .and_then(|e| e.to_str())
                    .filter(|e| valid_suffix(e))
                    .unwrap_or("bin"),
            };
            let mut file = tempfile::Builder::new()
                .prefix("reply-")
                .rand_bytes(32)
                .suffix(&format!(".{ext}"))
                .tempfile_in(&dir)?;
            file.write_all(&bytes)?;
            file.as_file().sync_data()?;
            let path = file.into_temp_path();
            let token = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|s| s.strip_prefix("reply-"))
                .ok_or_else(|| anyhow::anyhow!("Invalid attachment token"))?;
            let ordinal = parts.iter().filter(|p| p.target == part.target).count() + 1;
            let description = format!("{PREFIX}{token} ({name:?}, {size} bytes)")
                .replace("[#file ", "\\u005b#file ");
            parts.push(Part {
                target: part.target,
                marker: format!("[#file {ordinal}]"),
                description,
                path,
                image,
            });
        }
        Ok(Self(parts))
    }

    pub(crate) fn commit(mut self) {
        for part in &mut self.0 {
            part.path.disable_cleanup(true);
        }
    }

    pub(crate) fn apply_to_ask(
        &mut self,
        questions: &[AskQuestion],
        fields: &[form::Field<'_>],
        response: &mut AskResponse,
        inline: bool,
    ) -> Result<()> {
        ensure!(!response.is_declined(), "Declined reply");
        for answer in response.answers.iter().flatten() {
            ensure!(
                answer.comment_images.is_empty() && answer.other_images.is_empty(),
                "Mixed attachment formats"
            );
        }
        for part in &mut self.0 {
            let text = match &part.target {
                ReplyTarget::Field { bind } => {
                    ensure!(
                        fields.iter().any(|field| field.id == bind
                            && matches!(field.kind, form::FieldKind::Text { .. })),
                        "Expected text input"
                    );
                    let Some(serde_json::Value::String(text)) = response
                        .fields
                        .as_mut()
                        .and_then(|fields| fields.get_mut(bind))
                    else {
                        anyhow::bail!("Missing text input");
                    };
                    text
                }
                ReplyTarget::Other { question } | ReplyTarget::Comment { question, .. } => {
                    let i = question
                        .checked_sub(1)
                        .ok_or_else(|| anyhow::anyhow!("Invalid question"))?;
                    let q = questions
                        .get(i)
                        .ok_or_else(|| anyhow::anyhow!("Missing question"))?;
                    let a = response
                        .answers
                        .as_mut()
                        .and_then(|answers| answers.get_mut(i))
                        .ok_or_else(|| anyhow::anyhow!("Missing answer"))?;
                    ensure!(q.approval.is_none(), "Cannot attach files to approvals");
                    if let ReplyTarget::Comment { option, .. } = &part.target {
                        ensure!(
                            a.selected.contains(option)
                                && q.options.iter().filter(|o| o.label == *option).count() == 1,
                            "Inactive option"
                        );
                        if inline && let Some(image) = part.image.take() {
                            a.comment_images
                                .entry(option.clone())
                                .or_default()
                                .push(image);
                        }
                        a.comments.entry(option.to_owned()).or_default()
                    } else {
                        ensure!(
                            q.allow_other && (q.multi_select || a.selected.is_empty()),
                            "Inactive answer"
                        );
                        if inline && let Some(image) = part.image.take() {
                            a.other_images.push(image);
                        }
                        a.other.get_or_insert_default()
                    }
                }
            };
            if text.contains(&part.marker) {
                ensure!(
                    text.matches(&part.marker).take(17).count() <= 16,
                    "Too many file references."
                );
                *text = text.replace(&part.marker, &part.description);
            } else {
                if !text.is_empty() {
                    text.push(' ');
                }
                text.push_str(&part.description);
            }
        }
        Ok(())
    }

    pub(crate) fn applet_note(
        &self,
        view: &Node,
        action: &Action,
        key: Option<&str>,
        state: &serde_json::Value,
    ) -> Result<String> {
        fn count(view: &Node, filter: &impl Fn(&Node) -> bool) -> usize {
            usize::from(filter(view))
                + view
                    .children()
                    .into_iter()
                    .map(|child| count(child, filter))
                    .sum::<usize>()
        }
        ensure!(
            !action.is_host()
                && count(view, &|node| {
                    node.key.as_deref() == key
                        && matches!(&node.kind, NodeKind::Button { on_press, disabled: false, .. } if on_press == action)
                }) == 1,
            "This action is not available."
        );
        let fields = form::fields(view)?;
        form::validate_values(
            &fields,
            fields
                .iter()
                .filter_map(|f| {
                    state
                        .get(f.id)
                        .filter(|v| !v.is_null())
                        .map(|v| (f.id.to_owned(), v.clone()))
                })
                .collect(),
        )?;
        let mut out = String::new();
        for part in &self.0 {
            let ReplyTarget::Field { bind } = &part.target else {
                anyhow::bail!("Expected a form attachment.");
            };
            ensure!(
                state.get(bind).is_some_and(serde_json::Value::is_string)
                    && count(
                        view,
                        &|node| matches!(&node.kind, NodeKind::Input { bind: id, .. } if bind == id)
                            && node
                                .field
                                .as_ref()
                                .is_none_or(|field| field.mode == form::FieldMode::Default)
                    ) == 1,
                "Invalid attachment field."
            );
            out.push_str(&format!(
                "\nField {bind:?} {} = {}",
                part.marker, part.description
            ));
        }
        Ok(out)
    }
}
