use super::*;
use crate::session::tool_result_dir;
use sha2::{Digest, Sha256};
use std::fs;

fn session_with_call(name: &str, output: &str, error: bool) -> Session {
    let mut session = Session::create(None, None);
    session.add_message(
        Role::Assistant,
        vec![ContentBlock::ToolUse {
            id: "call".into(),
            name: name.into(),
            input: serde_json::json!({}),
            thought_signature: None,
        }],
    );
    session.add_tool_result(
        vec![ContentBlock::ToolResult {
            tool_use_id: "call".into(),
            content: output.into(),
            is_error: Some(error),
        }],
        1,
        None,
        None,
        None,
    );
    session
}

fn sample() -> (String, String, String) {
    let text = "Test 🦀\r\n".repeat(2500);
    let handle = format!("result:{:x}", Sha256::digest(text.as_bytes()));
    let notice = format!("Result stored ({} bytes): {handle}", text.len());
    (text, handle, notice)
}

#[test]
fn stored_result_matches_each_receipt_and_only_its_original_session() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let (text, handle, notice) = sample();
    let legacy = serde_json::json!({"bytes":text.len(),"handle":handle,"type":"object"});
    for (tool, body) in [
        ("codemode", format!("result:\n{notice}\nPreview")),
        ("exec", format!("console:\n{notice}. Use read_result.")),
        (
            "desktop",
            format!(
                "Result stored ({} bytes). Use read_result.\n{legacy}\n",
                text.len()
            ),
        ),
    ] {
        let original = session_with_call(tool, &body, false);
        let root = tool_result_dir(original.id()).unwrap();
        fs::create_dir_all(&root).unwrap();
        let path = root.join(&handle[7..]);
        fs::write(&path, &text).unwrap();
        let receipt = original.stored_result("call", &handle).unwrap();
        assert_eq!(receipt.read().unwrap(), text);
        assert!(original.stored_result("other", &handle).is_none());
        let other = session_with_call(tool, &body, false);
        assert!(
            other
                .stored_result("call", &handle)
                .unwrap()
                .read()
                .is_err()
        );
        fs::write(&path, "a".repeat(text.len())).unwrap();
        assert!(receipt.read().is_err());
        fs::write(&path, "short").unwrap();
        assert!(receipt.read().is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let elsewhere = root.join("elsewhere");
            fs::write(&elsewhere, &text).unwrap();
            fs::remove_file(&path).unwrap();
            symlink(elsewhere, &path).unwrap();
            assert!(receipt.read().is_err());
        }
    }
}

#[test]
fn stored_result_requires_a_unique_successful_call_and_an_exact_bounded_receipt() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let (_, handle, notice) = sample();
    for (name, body, failed) in [
        ("read", notice.clone(), false),
        ("exec", notice.clone(), true),
        ("codemode", format!("log:\n{notice}"), false),
        (
            "codemode",
            format!("Result stored (1048577 bytes): {handle}"),
            false,
        ),
        (
            "codemode",
            format!(
                "Result stored (1 bytes). Use read_result.\n{{\"handle\":\"{handle}\",\"bytes\":2}}"
            ),
            false,
        ),
    ] {
        assert!(
            session_with_call(name, &body, failed)
                .stored_result("call", &handle)
                .is_none()
        );
    }
    let mut session = session_with_call("codemode", &notice, false);
    assert!(session.stored_result("call", "result:../hidden").is_none());
    assert!(
        session
            .stored_result("call", &format!("result:{}", "f".repeat(64)))
            .is_none()
    );
    session.set_last_message_author(Some(MessageAuthor::Automation {
        source: "openrig".into(),
    }));
    assert!(session.stored_result("call", &handle).is_none());
    session.set_last_message_author(None);
    assert!(session.stored_result("call", &handle).is_some());
    let duplicate = session.last_message().unwrap().clone();
    session.append_stored_message(duplicate);
    assert!(session.stored_result("call", &handle).is_none());
}

#[test]
fn stored_result_rejects_invalid_utf8_with_an_authentic_size_and_digest() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let bytes = [0xff, 0xc0, 0x80];
    let digest = format!("{:x}", Sha256::digest(bytes));
    let handle = format!("result:{digest}");
    let session = session_with_call("exec", &format!("Result stored (3 bytes): {handle}"), false);
    let root = tool_result_dir(session.id()).unwrap();
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join(digest), bytes).unwrap();
    assert!(
        session
            .stored_result("call", &handle)
            .unwrap()
            .read()
            .is_err()
    );
}
