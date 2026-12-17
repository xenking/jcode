use std::{
    fs::File,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use pulldown_cmark::{Event, Parser, Tag};

const FILE: &str = "[#file:";
const COMMITS: &str = "[#commits:";

pub(super) enum Share<'a> {
    File(PathBuf),
    Commits {
        base: Option<&'a str>,
        head: &'a str,
    },
}

pub(super) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !matches!(name, "." | "..")
        && !name
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '/' | '\\' | ':'))
}

/// Markdown code samples are not requests to disclose files or commits.
pub(super) fn parse(text: &str) -> Result<(String, Vec<Share<'_>>)> {
    if !text.contains(FILE) && !text.contains(COMMITS) {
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
    let markers = text.match_indices("[#").filter_map(|(start, _)| {
        [FILE, COMMITS]
            .into_iter()
            .find(|marker| text[start..].starts_with(marker))
            .map(|marker| (start, marker))
    });
    for (start, marker) in markers {
        while code.peek().is_some_and(|span| span.end <= start) {
            code.next();
        }
        if start < cursor || code.peek().is_some_and(|span| span.contains(&start)) {
            continue;
        }
        let (value, _) = text[start + marker.len()..]
            .split_once(']')
            .context("unclosed DM attachment marker")?;
        ensure!(
            !value.contains(['\n', '\r', '[', '\0']),
            "invalid DM attachment marker"
        );
        message.push_str(&text[cursor..start]);
        if marker == FILE {
            shares.push(Share::File(relative_path(value)?));
            message.push_str("[attached file]");
        } else {
            let (base, head) = value
                .split_once("..")
                .map_or((None, value), |(base, head)| (Some(base), head));
            let revision = |rev: &str| {
                !rev.is_empty() && !rev.contains("..") && !rev.chars().any(char::is_whitespace)
            };
            ensure!(
                revision(head) && !head.starts_with('.') && base.is_none_or(revision),
                "DM commit marker must be [#commits:<head>] or [#commits:<base>..<head>]"
            );
            shares.push(Share::Commits { base, head });
            message.push_str("[attached commits]");
        }
        cursor = start + marker.len() + value.len() + 1;
    }
    message.push_str(&text[cursor..]);
    Ok((message, shares))
}

fn relative_path(value: &str) -> Result<PathBuf> {
    let path = Path::new(value);
    ensure!(
        path.file_name().is_some()
            && path
                .components()
                .all(|part| matches!(part, Component::Normal(_))),
        "DM file marker must name a path inside the sending session's working directory"
    );
    Ok(path.to_owned())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_commit_markers_do_not_interpret_code_samples() {
        let (text, shares) = parse(
            "see `[#commits:HEAD]`\n\n```\n[#commits:HEAD]\n```\n\n[#file:note] [#commits:main~2..feature] [#commits:HEAD]",
        ).unwrap();
        assert!(text.ends_with("[attached file] [attached commits] [attached commits]"));
        assert_eq!(text.matches("[#commits:HEAD]").count(), 2);
        assert!(matches!(
            shares.as_slice(),
            [
                Share::File(_),
                Share::Commits {
                    base: Some("main~2"),
                    head: "feature"
                },
                Share::Commits {
                    base: None,
                    head: "HEAD"
                }
            ]
        ));
        for invalid in [
            "[#commits:]",
            "[#commits:..HEAD]",
            "[#commits:one...two]",
            "[#commits:one..]",
            "[#commits:HEAD",
        ] {
            assert!(parse(invalid).is_err(), "{invalid}");
        }
    }
}
