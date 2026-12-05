use super::*;

struct NoNetworkProvider;

#[async_trait::async_trait]
impl crate::provider::Provider for NoNetworkProvider {
    async fn complete(
        &self,
        _: &[crate::message::Message],
        _: &[crate::message::ToolDefinition],
        _: &str,
        _: Option<&str>,
    ) -> anyhow::Result<crate::provider::EventStream> {
        anyhow::bail!("test must not call provider")
    }

    fn name(&self) -> &str {
        "mock"
    }

    fn fork(&self) -> Arc<dyn crate::provider::Provider> {
        Arc::new(Self)
    }
}

fn result(id: &str, content: &str, is_error: Option<bool>) -> Message {
    Message {
        role: Role::User,
        content: vec![ContentBlock::ToolResult {
            tool_use_id: id.into(),
            content: content.into(),
            is_error,
        }]
        .into(),
        timestamp: None,
        tool_duration_ms: None,
    }
}

fn texts(messages: &[Message]) -> Vec<&str> {
    messages
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult { content, .. } => Some(content.as_str()),
            _ => None,
        })
        .collect()
}

#[test]
fn later_copies_point_at_the_first_unchanged_tool_guidance() {
    let _lock = crate::storage::lock_test_env();
    let mut agent = Agent::new_provisional_with_initial_working_dir(
        Arc::new(NoNetworkProvider),
        Registry::empty(),
        None,
    );
    let guidance = BACKGROUND.paragraph;
    let first =
        format!("Tool 'bash' was moved to background by the user (task_id: 1).\n\n{guidance}");
    let later =
        format!("Tool 'bash' was moved to background by the user (task_id: 2).\n\n{guidance}");
    for (index, mut content, is_error) in [
        (0, first.clone(), None),
        (1, later.clone(), None),
        (2, later.clone(), Some(true)),
    ] {
        if is_error.is_none() {
            let mut output =
                ToolOutput::new(content).with_metadata(serde_json::json!({"background": true}));
            agent.dedup_tool_status_guidance("bash", &mut output);
            content = output.output;
        }
        agent.add_tool_result(
            vec![ContentBlock::ToolResult {
                tool_use_id: format!("call_{index}"),
                content,
                is_error,
            }],
            10,
            None,
            None,
        );
    }
    let messages = agent.session.provider_messages();
    let pointed = format!(
        "Tool 'bash' was moved to background by the user (task_id: 2).\n\n{}",
        BACKGROUND.pointer
    );
    assert_eq!(
        texts(messages),
        [first.as_str(), pointed.as_str(), later.as_str()]
    );
    let mut command_stdout = ToolOutput::new(later.clone());
    agent.dedup_tool_status_guidance("bash", &mut command_stdout);
    assert_eq!(command_stdout.output, later);
}

#[test]
fn projection_restores_only_the_first_pointer_without_a_full_copy() {
    for guidance in &ALL {
        let full = format!("status one\n\n{}", guidance.paragraph);
        let pointer = format!("status two\n\n{}", guidance.pointer);
        let failed = format!("failed\n\n{}", guidance.paragraph);

        let kept = vec![result("a", &full, None), result("b", &pointer, None)];
        let kept = restore_folded_guidance(kept);
        assert_eq!(texts(&kept), [full.as_str(), pointer.as_str()]);

        // An error result does not count as the visible copy.
        let folded = vec![
            result("e", &failed, Some(true)),
            result("b", &pointer, None),
            result("c", &pointer, None),
        ];
        let folded = restore_folded_guidance(folded);
        let restored = format!("status two\n\n{}", guidance.paragraph);
        assert_eq!(
            texts(&folded),
            [failed.as_str(), restored.as_str(), pointer.as_str()]
        );
    }
}
