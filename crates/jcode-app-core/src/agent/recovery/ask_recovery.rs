use super::*;
use anyhow::Context;

#[derive(Debug, PartialEq)]
struct InterruptedAsk {
    id: String,
    name: String,
    message_id: String,
    mcp: bool,
    input: serde_json::Value,
    result_index: Option<usize>,
}

fn interrupted_ask(session: &Session) -> Option<InterruptedAsk> {
    let assistant_index = session
        .iter_messages()
        .rposition(|message| message.role == Role::Assistant)?;
    if session.iter_messages_from(assistant_index + 1).any(|message| {
        message.role == Role::User
            && message.display_role.is_none()
            && message.content.iter().any(|block| matches!(block, ContentBlock::Text { text, .. }
                if !text.trim().is_empty() && !text.starts_with("[auto] ") && !text.starts_with("<system-reminder>")
                    // A worker's todo poke after the interruption is not the owner's reply.
                    && !crate::todo::is_auto_poke_message(text)))
    }) {
        return None;
    }
    let assistant = session.message_at(assistant_index)?;
    for block in &assistant.content {
        let ContentBlock::ToolUse {
            id, name, input, ..
        } = block
        else {
            continue;
        };
        let mcp =
            crate::tool::interactive::mcp_replay_probe(session.id(), &assistant.id, id).is_some();
        if !mcp && !crate::tool::applet::awaits_owner_input(name, input) {
            continue;
        }
        let interruption = format!("[Tool '{name}' interrupted by server reload after ");
        let result = session
            .iter_messages()
            .enumerate()
            .skip(assistant_index + 1)
            .rev()
            .find_map(|(index, message)| {
                message.content.iter().rev().find_map(|block| match block {
                    ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        is_error,
                    } if tool_use_id == id => Some((index, content, is_error)),
                    _ => None,
                })
            });
        let result_index = match result {
            Some((index, content, is_error))
                if is_error.unwrap_or(false) && content.starts_with(&interruption) =>
            {
                Some(index)
            }
            Some(_) => continue,
            None => None,
        };
        return Some(InterruptedAsk {
            id: id.clone(),
            name: name.clone(),
            message_id: assistant.id.clone(),
            mcp,
            input: input.clone(),
            result_index,
        });
    }
    None
}

impl Agent {
    pub(crate) fn interrupted_ask_tool_id(session: &crate::session::Session) -> Option<String> {
        interrupted_ask(session).map(|ask| ask.id)
    }

    pub(super) fn has_interrupted_ask(&self) -> bool {
        interrupted_ask(&self.session).is_some()
    }

    /// Replay an ask interrupted by reload before making another provider call.
    /// Its original tool use and interrupted result are already durable. Keeping
    /// that result until the answer is persisted also makes repeated reloads safe.
    pub(super) async fn resume_interrupted_ask(
        &mut self,
        event_tx: &crate::stream_batching::BatchingSender,
        turn: &crate::turn_cancel_registry::ActiveTurnGuard,
    ) -> Result<bool> {
        while let Some(ask) = interrupted_ask(&self.session) {
            let result_index = match ask.result_index {
                Some(index) => index,
                None => {
                    // A process can die before writing the interrupted result.
                    // Preserve the original unanswered call before presenting it.
                    self.add_message(Role::User, vec![ContentBlock::ToolResult {
                        tool_use_id: ask.id.clone(),
                        content: format!("[Tool '{}' interrupted by server reload after an uncheckpointed turn]", ask.name),
                        is_error: Some(true),
                    }]);
                    self.persist_session_now()?;
                    self.session.message_count() - 1
                }
            };
            let ctx = ToolContext {
                session_id: self.session.id().to_owned(),
                message_id: ask.message_id.clone(),
                tool_call_id: ask.id.clone(),
                working_dir: self.working_dir().map(PathBuf::from),
                stdin_request_tx: self.stdin_request_tx.clone(),
                graceful_shutdown_signal: Some(self.graceful_shutdown.clone()),
                execution_mode: ToolExecutionMode::AgentTurn,
            };
            let (output, is_error, stop) = tokio::select! {
                biased;
                _ = self.graceful_shutdown.notified() => {
                    if turn.interruption_reason() == Some(crate::turn_cancel_registry::TurnInterruptionReason::Reload) {
                        return Ok(false);
                    }
                    (crate::tool::ToolOutput::new(format!("[Tool '{}' cancelled by the user]", ask.name)), true, true)
                }
                result = crate::tool::applet::RECOVERABLE_WAIT
                    .scope((), crate::tool::interactive::MCP_CHECKPOINTABLE
                        .scope((), self.registry.execute(&ask.name, ask.input.clone(), ctx))) => {
                    // No attached user or another transient failure is not an answer.
                    // Leave the durable marker intact for the next recovery attempt.
                    match result {
                        Err(error) if ask.mcp => {
                            (crate::tool::ToolOutput::new(crate::util::format_error_chain(&error)), true, false)
                        }
                        result => {
                            let output = result?;
                    let declined = crate::tool::ask_output_record(&ask.name, &output)
                        .is_some_and(|record| record.declined());
                            (output, declined, declined)
                        }
                    }
                }
            };
            let mut side_pane_images =
                tool_output_side_pane_images(&ask.id, &ask.name, &ask.input, &output);
            let record = crate::tool::ask_output_record(&ask.name, &output);
            let mut blocks = tool_output_to_content_blocks(ask.id.clone(), output);
            if let Some(ContentBlock::ToolResult {
                is_error: error, ..
            }) = blocks.first_mut()
            {
                *error = is_error.then_some(true);
            }
            let mut messages = self.session.cloned_messages();
            messages[result_index].ask = record.clone();
            let content = &mut messages[result_index].content;
            let index = content
                .iter()
                .rposition(|block| {
                    matches!(block, ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == &ask.id)
                })
                .context("interrupted ask is missing its matching result")?;
            let first_ordinal = content[..index]
                .iter()
                .filter(|block| match block {
                    ContentBlock::Image { .. } => true,
                    ContentBlock::Text { text, .. } => text
                        .starts_with("[Older tool screenshot omitted from history; jcode-archive:"),
                    _ => false,
                })
                .count();
            content.splice(index..=index, blocks);
            self.session.replace_messages(messages);
            self.persist_session_now()?;
            crate::tool::applet::clear_completed_wait(
                self.session.id(),
                &ask.id,
                &ask.name,
                &ask.input,
            );
            if stop {
                crate::recovery_gate::cancel(self.session.id())?;
            } else if let Some(identity) = self.server_turn_observer().snapshot().1
                && !crate::recovery_gate::admit_ask_answer(&self.session, &identity, &ask.id)?
            {
                return Ok(false);
            }
            let stored = &self
                .session
                .message_at(result_index)
                .expect("transcript message");
            label_session_images(
                &self.session,
                &stored.id,
                first_ordinal,
                &mut side_pane_images,
            );
            let output_text = stored
                .content
                .iter()
                .find_map(|block| match block {
                    ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        ..
                    } if tool_use_id == &ask.id => Some(content.clone()),
                    _ => None,
                })
                .context("recovered ask is missing its persisted result")?;
            if event_tx
                .send(ServerEvent::ToolDone {
                    memory: None,
                    codemode: None,
                    ask: record,
                    id: ask.id,
                    name: ask.name,
                    output: output_text.clone(),
                    error: is_error.then_some(output_text),
                })
                .is_err()
            {
                logging::debug(
                    "Recovered ask result persisted after its event receiver disconnected",
                );
            }
            if !side_pane_images.is_empty()
                && event_tx
                    .send(ServerEvent::SidePaneImages {
                        session_id: self.session.id().to_owned(),
                        images: side_pane_images,
                    })
                    .is_err()
            {
                logging::debug(
                    "Recovered ask images persisted after its event receiver disconnected",
                );
            }
            if stop {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct TestProvider;
    #[async_trait::async_trait]
    impl Provider for TestProvider {
        async fn complete(
            &self,
            _: &[Message],
            _: &[ToolDefinition],
            _: &str,
            _: Option<&str>,
        ) -> Result<crate::provider::EventStream> {
            anyhow::bail!("provider must not run before the restored ask is answered")
        }
        fn name(&self) -> &str {
            "ask-recovery-test"
        }
        fn fork(&self) -> Arc<dyn Provider> {
            Arc::new(Self)
        }
    }

    struct TestHome {
        previous: Option<std::ffi::OsString>,
        _home: tempfile::TempDir,
    }
    impl TestHome {
        fn new() -> Self {
            let previous = jcode_env::var_os("JCODE_HOME");
            let home = tempfile::tempdir().unwrap();
            crate::env::set_var("JCODE_HOME", home.path());
            Self {
                previous,
                _home: home,
            }
        }
    }
    impl Drop for TestHome {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => crate::env::set_var("JCODE_HOME", value),
                None => crate::env::remove_var("JCODE_HOME"),
            }
        }
    }

    #[test]
    fn reload_interrupted_ask_is_recovered_from_persisted_history() {
        let mut session = Session::create_with_id("ask-recovery-test".into(), None, None);
        let input =
            json!({"questions":[{"question":"Which?","options":[{"label":"A"},{"label":"B"}]}]});
        session.add_message(
            Role::Assistant,
            vec![ContentBlock::ToolUse {
                id: "ask-1".into(),
                name: "ask".into(),
                input: input.clone(),
                thought_signature: None,
            }],
        );
        session.add_message(
            Role::User,
            vec![ContentBlock::ToolResult {
                tool_use_id: "ask-1".into(),
                content: "[Tool 'ask' interrupted by server reload after 0.2s]".into(),
                is_error: Some(true),
            }],
        );
        session.add_message(
            Role::User,
            vec![ContentBlock::Text {
                text: "[auto] continue".into(),
                cache_control: None,
            }],
        );
        let bytes = serde_json::to_vec(&session.cloned_messages()).unwrap();
        let mut restored = Session::create_with_id("ask-roundtrip".into(), None, None);
        for message in serde_json::from_slice::<Vec<StoredMessage>>(&bytes).unwrap() {
            restored.append_stored_message(message);
        }
        assert_eq!(
            interrupted_ask(&restored),
            Some(InterruptedAsk {
                id: "ask-1".into(),
                name: "ask".into(),
                message_id: restored.message_at(0).unwrap().id.clone(),
                mcp: false,
                input,
                result_index: Some(1)
            })
        );
    }

    #[test]
    fn a_workers_todo_poke_does_not_cancel_an_interrupted_owner_wait() {
        let mut session = Session::create_with_id("applet-worker-poke".into(), None, None);
        session.add_message(
            Role::Assistant,
            vec![ContentBlock::ToolUse {
                id: "applet-1".into(),
                name: "applet".into(),
                input: json!({"express":"root = Text(\"x\")","wait":true}),
                thought_signature: None,
            }],
        );
        session.add_message(
            Role::User,
            vec![ContentBlock::ToolResult {
                tool_use_id: "applet-1".into(),
                content: "[Tool 'applet' interrupted by server reload after 4.3s]".into(),
                is_error: Some(true),
            }],
        );
        session.add_message(
            Role::User,
            vec![ContentBlock::Text {
                text: "You have 1 incomplete todo. Continue working, or update the todo tool.\nActionable todos:\n- \"lane\"".into(),
                cache_control: None,
            }],
        );
        assert_eq!(
            interrupted_ask(&session).map(|ask| ask.id).as_deref(),
            Some("applet-1")
        );
    }

    #[test]
    fn dangling_ask_survives_reload_without_an_interrupted_result() {
        let mut session = Session::create_with_id("ask-uncheckpointed".into(), None, None);
        session.add_message(
            Role::Assistant,
            vec![ContentBlock::ToolUse {
                id: "original-ask".into(),
                name: "ask".into(),
                input: json!({"questions": []}),
                thought_signature: None,
            }],
        );
        let ask = interrupted_ask(&session)
            .expect("unanswered ask must never become a model continuation");
        assert_eq!(ask.id, "original-ask");
        assert_eq!(ask.result_index, None);
    }

    #[test]
    fn a_new_user_prompt_supersedes_both_dangling_and_interrupted_asks() {
        for with_interrupted_result in [false, true] {
            let mut session = Session::create_with_id("ask-new-input".into(), None, None);
            session.add_message(
                Role::Assistant,
                vec![ContentBlock::ToolUse {
                    id: "original-ask".into(),
                    name: "ask".into(),
                    input: json!({}),
                    thought_signature: None,
                }],
            );
            if with_interrupted_result {
                session.add_message(
                    Role::User,
                    vec![ContentBlock::ToolResult {
                        tool_use_id: "original-ask".into(),
                        content: "[Tool 'ask' interrupted by server reload after 0.2s]".into(),
                        is_error: Some(true),
                    }],
                );
            }
            session.add_message(
                Role::User,
                vec![ContentBlock::Text {
                    text: "New authoritative user prompt".into(),
                    cache_control: None,
                }],
            );
            assert!(
                interrupted_ask(&session).is_none(),
                "new user input supersedes the old unanswered ask"
            );
        }
    }

    #[test]
    fn a_later_answer_supersedes_an_interrupted_marker() {
        let mut session = Session::create_with_id("ask-superseded".into(), None, None);
        session.add_message(
            Role::Assistant,
            vec![ContentBlock::ToolUse {
                id: "call".into(),
                name: "ask".into(),
                input: json!({}),
                thought_signature: None,
            }],
        );
        session.add_message(
            Role::User,
            vec![ContentBlock::ToolResult {
                tool_use_id: "call".into(),
                content: "[Tool 'ask' interrupted by server reload after 0.2s]".into(),
                is_error: Some(true),
            }],
        );
        session.add_message(
            Role::User,
            vec![ContentBlock::ToolResult {
                tool_use_id: "call".into(),
                content: "User answers: B".into(),
                is_error: None,
            }],
        );
        assert!(interrupted_ask(&session).is_none());
    }

    #[tokio::test]
    async fn reload_replays_ask_and_persists_the_answer_before_continuing() {
        let _lock = crate::storage::lock_test_env();
        let _home = TestHome::new();
        let session_id = "ask-recovery-actual-session";
        let mut session = Session::create_with_id(session_id.into(), None, None);
        session.add_message(Role::Assistant, vec![ContentBlock::ToolUse {
            id: "ask-call".into(), name: "ask".into(),
            input: json!({"questions":[{"question":"Which?","options":[{"label":"A"},{"label":"B"}]}]}),
            thought_signature: None,
        }]);
        session.add_message(
            Role::User,
            vec![ContentBlock::ToolResult {
                tool_use_id: "ask-call".into(),
                content: "[Tool 'ask' interrupted by server reload after 0.2s]".into(),
                is_error: Some(true),
            }],
        );
        session.save().unwrap();
        drop(session);
        let restored = Session::load(session_id).unwrap();
        let provider: Arc<dyn Provider> = Arc::new(TestProvider);
        let registry = Registry::new(provider.clone()).await;
        let mut agent = Agent::new_with_session(provider, registry, restored, None);
        let (input_tx, mut input_rx) = mpsc::unbounded_channel();
        let _attachment = crate::tool::interactive::attach(session_id, input_tx.clone());
        agent.set_stdin_request_tx(input_tx);
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let events = crate::stream_batching::BatchingSender::new(event_tx, session_id.into());
        let guard = crate::turn_cancel_registry::register_active_turn(
            session_id,
            agent.graceful_shutdown.clone(),
        );
        let response = async {
            let request = tokio::time::timeout(Duration::from_secs(5), input_rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(request.request_id, "ask-ask-call");
            assert_eq!(request.ask_questions.unwrap()[0]["question"], "Which?");
            request
                .response_tx
                .send(json!({"answers":[{"selected":["B"],"comments":{"B":"reason"}}]}).to_string())
                .unwrap();
        };
        let (continued, ()) = tokio::join!(agent.resume_interrupted_ask(&events, &guard), response);
        assert!(continued.unwrap());
        assert!(
            matches!(event_rx.recv().await.unwrap(), ServerEvent::ToolDone { output, error: None, .. } if output.contains("B") && output.contains("reason"))
        );
        drop(agent);
        let reloaded = Session::load(session_id).unwrap();
        assert!(interrupted_ask(&reloaded).is_none());
        assert!(reloaded.iter_messages().flat_map(|message| message.content.iter()).any(|block| matches!(block,
            ContentBlock::ToolResult { tool_use_id, content, is_error } if tool_use_id == "ask-call" && content.contains("B") && content.contains("reason") && !is_error.unwrap_or(false)
        )));
    }

    #[tokio::test(start_paused = true)]
    async fn recovered_applet_keeps_the_original_call_and_first_action() {
        let _lock = crate::storage::lock_test_env();
        let _home = TestHome::new();
        let sid = "applet-recovery-session";
        let input =
            json!({"express":"root = Button(\"Refresh\", \"status.refresh\")", "wait":true});
        let mut session = Session::create_with_id(sid.into(), None, None);
        session.add_message(
            Role::Assistant,
            vec![ContentBlock::ToolUse {
                id: "applet-call".into(),
                name: "applet".into(),
                input: input.clone(),
                thought_signature: None,
            }],
        );
        session.save().unwrap();
        drop(session);

        let provider: Arc<dyn Provider> = Arc::new(TestProvider);
        let registry = Registry::new(provider.clone()).await;
        let desktop = crate::tool::interactive::attach_desktop(sid);
        let id = {
            let wait = registry.execute(
                "applet",
                input,
                ToolContext {
                    session_id: sid.into(),
                    message_id: "assistant-message".into(),
                    tool_call_id: "applet-call".into(),
                    working_dir: None,
                    stdin_request_tx: None,
                    graceful_shutdown_signal: None,
                    execution_mode: ToolExecutionMode::AgentTurn,
                },
            );
            let wait = crate::tool::applet::RECOVERABLE_WAIT.scope((), wait);
            tokio::pin!(wait);
            tokio::select! {
                result = &mut wait => panic!("owner wait finished without action: {result:?}"),
                () = tokio::time::sleep(Duration::from_secs(40 * 60)) => {},
            }
            let snapshot = crate::applets::snapshot_for_session(sid).unwrap();
            assert_eq!(snapshot.instances.len(), 1);
            snapshot.instances[0].id.clone()
        };
        drop(desktop);
        for response in ["first response", "duplicate response"] {
            let (_, route) =
                crate::applets::record_action(sid, &id, json!({"note":response}), |_, _| {
                    response.into()
                })
                .unwrap();
            assert!(matches!(route, crate::applets::ActionRoute::OwnerWait));
        }
        let restored = Session::load(sid).unwrap();
        let mut agent = Agent::new_with_session(provider, registry, restored, None);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let events = crate::stream_batching::BatchingSender::new(tx, sid.into());
        let guard =
            crate::turn_cancel_registry::register_active_turn(sid, agent.graceful_shutdown.clone());
        assert!(agent.resume_interrupted_ask(&events, &guard).await.unwrap());
        assert!(
            matches!(rx.recv().await.unwrap(), ServerEvent::ToolDone { name, output, error: None, .. }
            if name == "applet" && output.contains("first response") && !output.contains("duplicate response"))
        );
        let restored = Session::load(sid).unwrap();
        assert!(interrupted_ask(&restored).is_none());
        let result_count = restored
            .iter_messages()
            .flat_map(|message| message.content.iter())
            .filter(|block| {
                matches!(block, ContentBlock::ToolResult { tool_use_id, content, .. }
                if tool_use_id == "applet-call" && content.contains("first response"))
            })
            .count();
        assert_eq!(result_count, 1);
        let snapshot = crate::applets::snapshot_for_session(sid).unwrap();
        assert_eq!(snapshot.instances.len(), 1);
        assert_eq!(snapshot.instances[0].id, id);
        assert_eq!(snapshot.instances[0].document.revision, 1);
        assert_eq!(
            snapshot.instances[0].document.state,
            json!({"note":"first response"})
        );
        assert!(
            crate::applets::owner_wait_for_call(sid, "applet-call")
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn recovery_turn_waits_for_ask_before_provider() {
        let _lock = crate::storage::lock_test_env();
        let _home = TestHome::new();
        let session_id = "ask-recovery-turn";
        let mut session = Session::create_with_id(session_id.into(), None, None);
        session.add_message(Role::Assistant, vec![ContentBlock::ToolUse {
            id: "call".into(), name: "ask".into(),
            input: json!({"questions":[{"question":"Which?","options":[{"label":"A"},{"label":"B"}]}]}),
            thought_signature: None,
        }]);
        session.add_message(
            Role::User,
            vec![ContentBlock::ToolResult {
                tool_use_id: "call".into(),
                content: "[Tool 'ask' interrupted by server reload after 0.2s]".into(),
                is_error: Some(true),
            }],
        );
        session.save().unwrap();
        let restored = Session::load(session_id).unwrap();
        let provider: Arc<dyn Provider> = Arc::new(TestProvider);
        let registry = Registry::new(provider.clone()).await;
        let mut agent = Agent::new_with_session(provider, registry, restored, None);
        let (input_tx, mut input_rx) = mpsc::unbounded_channel();
        let _attachment = crate::tool::interactive::attach(session_id, input_tx.clone());
        agent.set_stdin_request_tx(input_tx);
        let lease = agent.claim_server_turn().unwrap();
        let (event_tx, _event_rx) = mpsc::unbounded_channel();
        let reply = async {
            let request = tokio::time::timeout(Duration::from_secs(3), input_rx.recv())
                .await
                .expect("recovery turn must replay ask before provider")
                .expect("request channel open");
            request
                .response_tx
                .send(json!({"answers":[{"selected":["B"]}]}).to_string())
                .unwrap();
        };
        let (result, ()) = tokio::join!(
            agent.run_reserved_streaming_mpsc(
                &lease,
                "",
                vec![],
                Some("continue after reload".into()),
                event_tx,
                None,
                None,
                None
            ),
            reply
        );
        assert!(
            result.is_err(),
            "test provider intentionally fails after the answer"
        );
        assert!(interrupted_ask(&Session::load(session_id).unwrap()).is_none());
    }

    #[tokio::test]
    async fn reload_checkpoint_is_acknowledged_after_turn_cancel_signal_resets() {
        let _lock = crate::storage::lock_test_env();
        let _home = TestHome::new();
        let session_id = "ask-checkpoint-after-reset";
        let mut session = Session::create_with_id(session_id.into(), None, None);
        session.add_message(Role::Assistant, vec![ContentBlock::ToolUse {
            id: "original-ask".into(), name: "ask".into(),
            input: json!({"questions":[{"question":"Continue?","options":[{"label":"A"},{"label":"B"}]}]}),
            thought_signature: None,
        }]);
        session.save().unwrap();
        let provider: Arc<dyn Provider> = Arc::new(TestProvider);
        let registry = Registry::new(provider.clone()).await;
        let mut agent = Agent::new_with_session(provider, registry, session, None);
        let lease = agent.claim_server_turn().unwrap();
        let signal = agent.graceful_shutdown.clone();
        let (input_tx, mut input_rx) = mpsc::unbounded_channel();
        let _attachment = crate::tool::interactive::attach(session_id, input_tx.clone());
        agent.set_stdin_request_tx(input_tx);
        let (event_tx, _event_rx) = mpsc::unbounded_channel();
        let reload = async {
            let _request = tokio::time::timeout(Duration::from_secs(3), input_rx.recv())
                .await
                .unwrap()
                .unwrap();
            crate::turn_activity::global().checkpoint_requested(session_id);
            crate::turn_cancel_registry::mark_interruption(
                session_id,
                crate::turn_cancel_registry::TurnInterruptionReason::Reload,
            );
            signal.fire();
        };
        let (result, ()) = tokio::join!(
            agent.run_reserved_streaming_mpsc(
                &lease,
                "",
                vec![],
                Some("continue after reload".into()),
                event_tx,
                None,
                None,
                None
            ),
            reload,
        );
        result.unwrap();
        assert!(
            !agent.is_graceful_shutdown(),
            "turn guard resets its cancellation signal before returning"
        );
        let snapshot = crate::turn_activity::global().snapshot();
        let activity = snapshot.session(session_id).unwrap();
        assert!(
            !activity.checkpoint_pending,
            "a successfully saved interrupted turn must acknowledge its checkpoint after signal reset"
        );
        assert!(Agent::interrupted_ask_tool_id(&Session::load(session_id).unwrap()).is_some());
    }

    #[tokio::test]
    async fn repeated_reload_preserves_ask_but_user_cancel_closes_it() {
        let _lock = crate::storage::lock_test_env();
        let _home = TestHome::new();
        for (session_id, reason, remains_pending) in [
            (
                "ask-recovery-again",
                crate::turn_cancel_registry::TurnInterruptionReason::Reload,
                true,
            ),
            (
                "ask-recovery-cancel",
                crate::turn_cancel_registry::TurnInterruptionReason::Cancel,
                false,
            ),
        ] {
            let mut session = Session::create_with_id(session_id.into(), None, None);
            session.add_message(Role::Assistant, vec![ContentBlock::ToolUse {
                id: "call".into(), name: "ask".into(),
                input: json!({"questions":[{"question":"Which?","options":[{"label":"A"},{"label":"B"}]}]}),
                thought_signature: None,
            }]);
            session.add_message(
                Role::User,
                vec![ContentBlock::ToolResult {
                    tool_use_id: "call".into(),
                    content: "[Tool 'ask' interrupted by server reload after 0.2s]".into(),
                    is_error: Some(true),
                }],
            );
            session.save().unwrap();
            let provider: Arc<dyn Provider> = Arc::new(TestProvider);
            let registry = Registry::new(provider.clone()).await;
            let mut agent = Agent::new_with_session(
                provider,
                registry,
                Session::load(session_id).unwrap(),
                None,
            );
            let (input_tx, mut input_rx) = mpsc::unbounded_channel();
            let _attachment = crate::tool::interactive::attach(session_id, input_tx.clone());
            agent.set_stdin_request_tx(input_tx);
            let (event_tx, mut event_rx) = mpsc::unbounded_channel();
            let events = crate::stream_batching::BatchingSender::new(event_tx, session_id.into());
            let signal = agent.graceful_shutdown.clone();
            let guard =
                crate::turn_cancel_registry::register_active_turn(session_id, signal.clone());
            let interrupt = async {
                let _request = tokio::time::timeout(Duration::from_secs(5), input_rx.recv())
                    .await
                    .unwrap()
                    .unwrap();
                crate::turn_cancel_registry::mark_interruption(session_id, reason);
                signal.fire();
            };
            let (result, ()) =
                tokio::join!(agent.resume_interrupted_ask(&events, &guard), interrupt);
            assert!(!result.unwrap());
            let restored = Session::load(session_id).unwrap();
            assert_eq!(interrupted_ask(&restored).is_some(), remains_pending);
            if remains_pending {
                assert!(event_rx.try_recv().is_err());
            } else {
                assert!(matches!(
                    event_rx.try_recv().unwrap(),
                    ServerEvent::ToolDone { error: Some(_), .. }
                ));
            }
        }
    }

    #[tokio::test]
    async fn restored_ask_waits_until_a_client_reattaches() {
        let _lock = crate::storage::lock_test_env();
        let _home = TestHome::new();
        let session_id = "ask-recovery-late-client";
        let mut session = Session::create_with_id(session_id.into(), None, None);
        session.add_message(Role::Assistant, vec![ContentBlock::ToolUse {
            id: "call".into(), name: "ask".into(),
            input: json!({"questions":[{"question":"Which?","options":[{"label":"A"},{"label":"B"}]}]}),
            thought_signature: None,
        }]);
        session.add_message(
            Role::User,
            vec![ContentBlock::ToolResult {
                tool_use_id: "call".into(),
                content: "[Tool 'ask' interrupted by server reload after 0.2s]".into(),
                is_error: Some(true),
            }],
        );
        session.save().unwrap();
        let provider: Arc<dyn Provider> = Arc::new(TestProvider);
        let registry = Registry::new(provider.clone()).await;
        let mut agent =
            Agent::new_with_session(provider, registry, Session::load(session_id).unwrap(), None);
        let (event_tx, _event_rx) = mpsc::unbounded_channel();
        let events = crate::stream_batching::BatchingSender::new(event_tx, session_id.into());
        let guard = crate::turn_cancel_registry::register_active_turn(
            session_id,
            agent.graceful_shutdown.clone(),
        );
        let answer = async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let (tx, mut rx) = mpsc::unbounded_channel();
            let _attachment = crate::tool::interactive::attach(session_id, tx);
            let request = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .expect("ask must wait for the reattached client")
                .unwrap();
            request
                .response_tx
                .send(json!({"answers":[{"selected":["B"]}]}).to_string())
                .unwrap();
        };
        let (result, ()) = tokio::join!(agent.resume_interrupted_ask(&events, &guard), answer);
        assert!(result.unwrap());
        assert!(interrupted_ask(&Session::load(session_id).unwrap()).is_none());
    }
}
