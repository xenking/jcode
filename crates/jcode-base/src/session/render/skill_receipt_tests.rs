use super::*;
use crate::message::Role;
use serde_json::json;
use sha2::{Digest, Sha256};

const MARKDOWN: &str =
    "## Skill: test\n\n**Base directory**: /work\n\n# Skill: test\n\nExact 🦀 text.\n";

fn display(session: &Session, name: &str, input: Value, result: &str) -> String {
    let mut session = session.clone();
    session.add_message(
        Role::Assistant,
        vec![ContentBlock::ToolUse {
            id: "probe".into(),
            name: name.into(),
            input,
            thought_signature: None,
        }],
    );
    session.add_tool_result(
        vec![ContentBlock::ToolResult {
            tool_use_id: "probe".into(),
            content: result.into(),
            is_error: None,
        }],
        0,
        None,
        None,
        None,
    );
    super::super::render_messages(&session)
        .into_iter()
        .find(|row| row.role == "tool")
        .unwrap()
        .content
}

fn artifact(session: &Session, text: &str) -> (String, std::path::PathBuf) {
    let digest = format!("{:x}", Sha256::digest(text.as_bytes()));
    let dir = tool_result_dir(session.id()).unwrap();
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(&digest);
    fs::write(&path, text).unwrap();
    (format!("result:{digest}"), path)
}

#[test]
fn skill_receipt_formats_and_non_loads() {
    let _sandbox = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let session = Session::create(None, None);
    let (handle, _) = artifact(&session, MARKDOWN);
    assert_eq!(
        display(&session, "Skill", json!({"skill": "test"}), MARKDOWN),
        MARKDOWN
    );
    let bytes = MARKDOWN.len();
    let header = format!("Result stored ({bytes} bytes): {handle}");
    for receipt in [
        header.clone(),
        format!("{header}. Use read_result."),
        format!(
            "{header}\n8 lines, 12 bytes omitted. read_result select={{\"kind\":\"bytes\",\"offset\":0}}.\n\n[…]\nExact 🦀 text.\n"
        ),
        format!(
            "Result stored ({bytes} bytes). Use read_result.\n{}",
            json!({"handle": handle, "bytes": bytes, "type": "text", "preview": "## Skill: test"})
        ),
    ] {
        assert_eq!(
            display(&session, "Skill", json!({"skill": "test"}), &receipt),
            MARKDOWN
        );
        assert_eq!(display(&session, "bash", json!({}), &receipt), receipt);
        assert_eq!(
            display(&session, "skill_manage", json!({"action":"list"}), &receipt),
            receipt
        );
    }
}

#[test]
fn skill_receipt_rejects_unverified_artifacts() {
    let _sandbox = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let session = Session::create(None, None);
    let unrelated = Session::create(None, None);
    let (handle, path) = artifact(&session, MARKDOWN);
    let bytes = MARKDOWN.len();
    let receipt = format!("Result stored ({bytes} bytes): {handle}");
    let unavailable = |session: &Session, receipt: &str| {
        let shown = display(
            session,
            "skill",
            json!({"action":"load", "name":"test"}),
            receipt,
        );
        assert!(shown.contains("unavailable"), "{shown}");
        assert!(
            !shown.contains("result:") && !shown.contains("read_result"),
            "{shown}"
        );
    };
    unavailable(&unrelated, &receipt);
    unavailable(
        &session,
        &format!("Result stored ({} bytes): {handle}", bytes + 1),
    );
    unavailable(
        &session,
        &format!("Result stored ({} bytes): {handle}", MAX_SNAPSHOT_BYTES + 1),
    );
    unavailable(
        &session,
        &format!("Result stored ({bytes} bytes): result:../../SKILL.md"),
    );
    let impostor = MARKDOWN.replace("Exact", "Wrong");
    fs::write(&path, impostor).unwrap();
    unavailable(&session, &receipt);

    #[cfg(unix)]
    {
        fs::remove_file(&path).unwrap();
        let (_, foreign_path) = artifact(&unrelated, MARKDOWN);
        std::os::unix::fs::symlink(foreign_path, path).unwrap();
        unavailable(&session, &receipt);
    }
}
