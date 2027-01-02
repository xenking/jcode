#[derive(Clone, Default)]
struct SdkCallbackProvider {
    calls: Arc<std::sync::atomic::AtomicUsize>,
}

struct NeverReturningTool(Arc<tokio::sync::Notify>);

#[async_trait]
impl crate::tool::Tool for NeverReturningTool {
    fn name(&self) -> &str {
        "bash"
    }
    fn description(&self) -> &str {
        "A test tool that never returns"
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    async fn execute(
        &self,
        _: serde_json::Value,
        _: crate::tool::ToolContext,
    ) -> Result<crate::tool::ToolOutput> {
        self.0.notify_one();
        std::future::pending().await
    }
}
#[async_trait]
impl Provider for SdkCallbackProvider {
    async fn complete(
        &self,
        _: &[Message],
        tools: &[ToolDefinition],
        _: &str,
        _: Option<&str>,
    ) -> Result<EventStream> {
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "read");
        assert_eq!(tools[0].description, "SDK read callback");
        let events = if self.calls.fetch_add(1, Ordering::SeqCst).is_multiple_of(2) {
            vec![
                StreamEvent::ToolUseStart {
                    id: "model-call".into(),
                    name: "read".into(),
                },
                StreamEvent::ToolInputDelta("{}".into()),
                StreamEvent::ToolUseEnd,
                StreamEvent::MessageEnd {
                    stop_reason: Some("tool_use".into()),
                },
            ]
        } else {
            vec![
                StreamEvent::TextDelta("callback completed".into()),
                StreamEvent::MessageEnd {
                    stop_reason: Some("end_turn".into()),
                },
            ]
        };
        Ok(Box::pin(stream::iter(events.into_iter().map(Ok))))
    }
    fn name(&self) -> &str {
        "sdk-callback-test"
    }
    fn fork(&self) -> Arc<dyn Provider> {
        Arc::new(self.clone())
    }
}

type CapturedImages = Arc<std::sync::Mutex<Vec<Vec<(String, String)>>>>;

#[derive(Clone, Default)]
struct TerminalSocketProvider {
    calls: Arc<std::sync::atomic::AtomicUsize>,
    messages: Arc<std::sync::Mutex<Vec<Vec<String>>>>,
    images: CapturedImages,
    first_started: Arc<tokio::sync::Notify>,
    finish_first: Arc<tokio::sync::Notify>,
    reject_first: Arc<std::sync::atomic::AtomicBool>,
    fail_catalog: Arc<std::sync::atomic::AtomicBool>,
    churn_catalog: Arc<std::sync::atomic::AtomicBool>,
    catalog_revision: Arc<std::sync::atomic::AtomicUsize>,
    ask_after_reattach: Arc<std::sync::atomic::AtomicBool>,
    steer_tool: Arc<std::sync::atomic::AtomicBool>,
    long_tool: Arc<std::sync::atomic::AtomicBool>,
    effort: Arc<std::sync::Mutex<Option<String>>>,
}

#[async_trait]
impl Provider for TerminalSocketProvider {
    async fn complete(
        &self,
        messages: &[Message],
        _: &[ToolDefinition],
        _: &str,
        _: Option<&str>,
    ) -> Result<EventStream> {
        self.images.lock().unwrap().push(
            messages
                .iter()
                .flat_map(|message| message.content.iter())
                .filter_map(|block| match block {
                    ContentBlock::Image { media_type, data } => {
                        Some((media_type.clone(), data.clone()))
                    }
                    _ => None,
                })
                .collect(),
        );
        self.messages.lock().unwrap().push(
            messages
                .iter()
                .filter(|message| message.role == Role::User)
                .flat_map(|message| message.content.iter())
                .filter_map(|block| match block {
                    ContentBlock::Text { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .collect(),
        );
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            self.first_started.notify_one();
            self.finish_first.notified().await;
            if self.reject_first.load(Ordering::SeqCst) {
                anyhow::bail!("400 invalid_request_error: test rejection");
            }
            if self.long_tool.load(Ordering::SeqCst) {
                return Ok(Box::pin(stream::iter(vec![
                    Ok(StreamEvent::ToolUseStart {
                        id: "long-tool".into(),
                        name: "bash".into(),
                    }),
                    Ok(StreamEvent::ToolInputDelta(
                        r#"{"command":"sleep 30","intent":"test interrupting a blocked tool"}"#
                            .into(),
                    )),
                    Ok(StreamEvent::ToolUseEnd),
                    Ok(StreamEvent::MessageEnd {
                        stop_reason: Some("tool_use".into()),
                    }),
                ])));
            }
            if self.steer_tool.load(Ordering::SeqCst) {
                return Ok(Box::pin(stream::iter(vec![
                    Ok(StreamEvent::ToolUseStart {
                        id: "steer-tool".into(),
                        name: "bash".into(),
                    }),
                    Ok(StreamEvent::ToolInputDelta(
                        r#"{"command":"printf queue-boundary","intent":"test queue boundary"}"#
                            .into(),
                    )),
                    Ok(StreamEvent::ToolUseEnd),
                    Ok(StreamEvent::MessageEnd {
                        stop_reason: Some("tool_use".into()),
                    }),
                ])));
            }
            if self.ask_after_reattach.load(Ordering::SeqCst) {
                return Ok(Box::pin(stream::iter(vec![
                    Ok(StreamEvent::ToolUseStart { id: "ask-after-reattach".into(), name: "ask".into() }),
                    Ok(StreamEvent::ToolInputDelta(r#"{"questions":[{"question":"Which?","options":[{"label":"A"},{"label":"B"}]}]}"#.into())),
                    Ok(StreamEvent::ToolUseEnd),
                    Ok(StreamEvent::MessageEnd { stop_reason: Some("tool_use".into()) }),
                ])));
            }
        }
        Ok(Box::pin(stream::iter(vec![
            Ok(StreamEvent::TextDelta("completed".into())),
            Ok(StreamEvent::MessageEnd {
                stop_reason: Some("end_turn".into()),
            }),
        ])))
    }

    fn name(&self) -> &str {
        "terminal-socket-test"
    }

    fn reasoning_effort(&self) -> Option<String> {
        self.effort.lock().unwrap().clone()
    }

    fn set_reasoning_effort(&self, effort: &str) -> Result<()> {
        *self.effort.lock().unwrap() = Some(effort.to_owned());
        Ok(())
    }

    fn fork(&self) -> Arc<dyn Provider> {
        Arc::new(self.clone())
    }

    fn available_models_display(&self) -> Vec<String> {
        assert!(
            !self.fail_catalog.load(Ordering::SeqCst),
            "injected catalog worker failure"
        );
        let mut models = vec![self.model()];
        if self.catalog_revision.load(Ordering::SeqCst) > 0 {
            models.push("fixture-future-model".into());
        }
        models
    }

    fn model_routes(&self) -> Vec<crate::provider::ModelRoute> {
        self.available_models_display()
            .into_iter()
            .map(|model| crate::provider::ModelRoute {
                speed_options: Vec::new(),
                reasoning_efforts: None,
                model,
                provider: "fixture".into(),
                api_method: "fixture".into(),
                available: true,
                detail: String::new(),
                usage: None,
                cheapness: None,
                account: None,
                icon: None,
            })
            .collect()
    }

    async fn refresh_model_catalog(&self) -> Result<crate::provider::ModelCatalogRefreshSummary> {
        // Only explicit refresh may bypass the fresh cached fallback.
        self.catalog_revision.fetch_add(1, Ordering::SeqCst);
        Ok(crate::provider::ModelCatalogRefreshSummary::default())
    }

    fn catalog_sharing_identity(&self) -> Option<String> {
        if self.churn_catalog.load(Ordering::SeqCst) {
            self.catalog_revision.fetch_add(1, Ordering::SeqCst);
        }
        Some(format!(
            "terminal-socket/{:p}/{}",
            Arc::as_ptr(&self.calls),
            self.catalog_revision.load(Ordering::SeqCst)
        ))
    }
}

async fn sdk_socket_workflow(response_only: bool, terminal_race: bool, identity_capability: bool) {
    sdk_socket_cancel_workflow(
        response_only,
        terminal_race,
        identity_capability,
        false,
        false,
        false,
        false,
        None,
    )
    .await;
}
