use std::{
    fs::File,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use pulldown_cmark::{Event, Parser, Tag};

const MARKER: &str = "[#file:";

pub(super) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !matches!(name, "." | "..")
        && !name
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '/' | '\\' | ':'))
}

/// A file share is explicit and local to the sender's working directory.
/// Markdown code samples are not requests to disclose files.
pub(super) fn parse(text: &str) -> Result<(String, Vec<PathBuf>)> {
    if !text.contains(MARKER) {
        return Ok((text.to_owned(), Vec::new()));
    }
    let mut code = Parser::new(text)
        .into_offset_iter()
        .filter_map(|(event, span)| {
            matches!(event, Event::Start(Tag::CodeBlock(_)) | Event::Code(_)).then_some(span)
        })
        .peekable();
    let mut shares = Vec::new();
    let mut message = String::new();
    let mut cursor = 0;
    for (start, _) in text.match_indices(MARKER) {
        while code.peek().is_some_and(|span| span.end <= start) {
            code.next();
        }
        if start < cursor || code.peek().is_some_and(|span| span.contains(&start)) {
            continue;
        }
        let (path, _) = text[start + MARKER.len()..]
            .split_once(']')
            .context("unclosed DM file marker")?;
        ensure!(
            !path.contains(['\n', '\r', '[', '\0']),
            "invalid DM file marker"
        );
        let path = Path::new(path);
        ensure!(
            path.file_name().is_some()
                && path
                    .components()
                    .all(|part| matches!(part, Component::Normal(_))),
            "DM file marker must name a path inside the sending session's working directory"
        );
        message.push_str(&text[cursor..start]);
        message.push_str("[attached file]");
        shares.push(path.to_owned());
        cursor = start + MARKER.len() + path.as_os_str().len() + 1;
    }
    message.push_str(&text[cursor..]);
    Ok((message, shares))
}

#[cfg(unix)]
pub(super) fn open(cwd: &Path, path: &Path) -> Result<(String, File)> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| valid_name(name))
        .context("invalid DM filename")?;
    let mut dir = File::open(cwd)?;
    let mut components = path.components().peekable();
    while let Some(Component::Normal(part)) = components.next() {
        let part = CString::new(part.as_bytes())?;
        let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
        if components.peek().is_some() {
            dir = jcode_sys::openat(&dir, &part, flags | libc::O_DIRECTORY, 0)?;
        } else {
            let file = jcode_sys::openat(&dir, &part, flags, 0)?;
            ensure!(
                file.metadata()?.is_file(),
                "DM attachment is not a regular file"
            );
            return Ok((name.to_owned(), file));
        }
    }
    anyhow::bail!("invalid DM attachment path")
}

#[cfg(not(unix))]
pub(super) fn open(_: &Path, _: &Path) -> Result<(String, File)> {
    anyhow::bail!("confined DM file shares are not available on this platform")
}
