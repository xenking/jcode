//! Two sessions on two providers, attached repeatedly while the other one is
//! active: every payload that names a provider or account names the attached
//! session's own, never the daemon's shared provider or the other session's.

use super::*;

/// A provider with one identity: what it is called and which login it serves.
#[derive(Clone)]
struct Fake {
    label: &'static str,
    model: &'static str,
    account: Option<&'static str>,
}

#[async_trait]
impl Provider for Fake {
    async fn complete(
        &self,
        _: &[Message],
        _: &[ToolDefinition],
        _: &str,
        _: Option<&str>,
    ) -> Result<EventStream> {
        anyhow::bail!("not used")
    }
    fn name(&self) -> &str {
        self.label
    }
    fn fork(&self) -> Arc<dyn Provider> {
        Arc::new(self.clone())
    }
    fn model(&self) -> String {
        self.model.to_string()
    }
    fn serving_oauth_account_label(&self) -> Option<String> {
        self.account.map(str::to_string)
    }
    fn active_resolved_credential(&self) -> Option<jcode_provider_core::ResolvedCredential> {
        self.account
            .map(|_| jcode_provider_core::ResolvedCredential::Oauth)
    }
}

const OPENAI: Fake = Fake {
    label: "OpenAI",
    model: "gpt-6.2-sol",
    account: Some("openai-otter"),
};
// Serving, but no request has resolved its account yet.
const CLAUDE: Fake = Fake {
    label: "Claude",
    model: "claude-opus-5-5",
    account: None,
};

type Identity = (Option<String>, Option<String>, Option<String>);

/// A saved session as an older build left it: a model and its route, no provider key.
fn saved(id: &str, model: &str, method: Option<&str>, provider: Fake) -> Arc<Mutex<Agent>> {
    let mut session = crate::session::Session::create_with_id(id.to_string(), None, None);
    session.apply_route(crate::session::Route {
        model: Some(model.to_string()),
        route_api_method: method.map(str::to_string),
        ..session.route()
    });
    session.append_stored_message(crate::session::StoredMessage {
        author: None,
        memory: None,
        codemode: None,
        ask: None,
        attachment_data: None,
        id: format!("msg-{id}"),
        role: crate::message::Role::User,
        content: vec![crate::message::ContentBlock::Text {
            text: "hello".to_string(),
            cache_control: None,
        }]
        .into(),
        display_role: None,
        timestamp: None,
        tool_duration_ms: None,
        token_usage: None,
    });
    session.save().unwrap();
    let agent =
        Agent::new_with_session(Arc::new(provider), Registry::empty(), session.clone(), None);
    // Building the agent rewrote the record with the provider's own key: put it
    // back as an older build left it.
    session.replace_messages(session.cloned_messages());
    session.save().unwrap();
    Arc::new(Mutex::new(agent))
}

async fn read_history(event_source: crate::transport::Stream) -> crate::protocol::ServerEvent {
    let mut bytes = Vec::new();
    let mut stream = event_source;
    stream.read_to_end(&mut bytes).await.unwrap();
    serde_json::from_str(String::from_utf8(bytes).unwrap().lines().next().unwrap()).unwrap()
}

fn identity(event: crate::protocol::ServerEvent) -> Identity {
    match event {
        crate::protocol::ServerEvent::History {
            provider_name,
            provider_oauth_account_label,
            provider_account_label,
            provider_model,
            ..
        } => {
            assert_eq!(provider_oauth_account_label, provider_account_label);
            (provider_name, provider_account_label, provider_model)
        }
        other => panic!("expected history, got {other:?}"),
    }
}

/// The catalog reply (`get_model_catalog`) and the attach history for `session_id`.
async fn answers(
    session_id: &str,
    agent: &Arc<Mutex<Agent>>,
    daemon: &Arc<dyn Provider>,
) -> (Identity, Identity) {
    let (a, b) = crate::transport::stream_pair().unwrap();
    let (_, write) = a.into_split();
    let writer = Arc::new(Mutex::new(write));
    handle_get_model_catalog(1, session_id, agent, daemon, &writer)
        .await
        .unwrap();
    drop(writer);
    let catalog = identity(read_history(b).await);

    let sessions = Arc::new(crate::server::session_manager::SessionManager::from_agents(
        HashMap::from([(session_id.to_string(), Arc::clone(agent))]),
    ));
    let connections = Arc::new(RwLock::new(HashMap::<String, ClientConnectionInfo>::new()));
    let count = Arc::new(RwLock::new(1usize));
    let (a, b) = crate::transport::stream_pair().unwrap();
    let (_, write) = a.into_split();
    let writer = Arc::new(Mutex::new(write));
    handle_get_history(
        2,
        session_id,
        false,
        agent,
        daemon,
        &sessions,
        &connections,
        &count,
        &writer,
        "s",
        "x",
        None,
        false,
        false,
        None,
    )
    .await
    .unwrap();
    drop(writer);
    (catalog, identity(read_history(b).await))
}

#[test]
fn attaching_a_session_names_its_own_provider_and_account_while_another_session_is_active() {
    let _guard = crate::storage::lock_test_env();
    let home = tempfile::TempDir::new().unwrap();
    let previous = jcode_env::var_os("JCODE_HOME");
    crate::env::set_var("JCODE_HOME", home.path());
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            // The daemon's shared provider is OpenAI on `openai-otter`. One session
            // runs a Claude model on its own account (the record's route), the
            // other the daemon's OpenAI model.
            let daemon: Arc<dyn Provider> = Arc::new(OPENAI);
            let claude = saved(
                "session_identity_claude",
                "claude-opus-5-5",
                Some("claude-oauth@claude-otter"),
                CLAUDE,
            );
            let openai = saved(
                "session_identity_openai",
                "gpt-6.2-sol",
                Some("openai-oauth@openai-otter"),
                OPENAI,
            );
            let unrouted = saved("session_identity_unrouted", "claude-opus-5-5", None, CLAUDE);
            let anthropic = Some("Anthropic".to_string());
            let own_claude: Identity = (
                anthropic.clone(),
                Some("claude-otter".into()),
                Some("claude-opus-5-5".into()),
            );
            let live_claude: Identity =
                (Some("Claude".into()), None, Some("claude-opus-5-5".into()));
            let own_openai: Identity = (
                Some("OpenAI".into()),
                Some("openai-otter".into()),
                Some("gpt-6.2-sol".into()),
            );

            for attach in 1..=3 {
                // The other session holds its agent for a turn; this one's agent is
                // busy too on the first attach (the prefetch of the one before).
                let _other_turn = openai.lock().await;
                let busy = (attach != 2).then(|| claude.try_lock().unwrap());
                let (catalog, history) = answers("session_identity_claude", &claude, &daemon).await;
                // Free, the agent's own provider answers: Claude, its account not
                // resolved yet. Busy, the record does.
                let expected = if busy.is_some() {
                    &own_claude
                } else {
                    &live_claude
                };
                assert_eq!(&catalog, expected, "catalog, attach {attach}");
                assert_eq!(&history, expected, "history, attach {attach}");
                drop(busy);
            }
            for attach in 1..=3 {
                let _other_turn = claude.lock().await;
                let busy = (attach != 2).then(|| openai.try_lock().unwrap());
                let (catalog, history) = answers("session_identity_openai", &openai, &daemon).await;
                assert_eq!(catalog, own_openai, "catalog, attach {attach}");
                assert_eq!(history, own_openai, "history, attach {attach}");
                drop(busy);
            }
            // A route that names no account: none, not the daemon's or another's.
            let busy = unrouted.try_lock().unwrap();
            let (catalog, history) = answers("session_identity_unrouted", &unrouted, &daemon).await;
            drop(busy);
            for answer in [catalog, history] {
                assert_eq!(
                    answer,
                    (anthropic.clone(), None, Some("claude-opus-5-5".into()))
                );
            }
        });
    match previous {
        Some(home) => crate::env::set_var("JCODE_HOME", home),
        None => crate::env::remove_var("JCODE_HOME"),
    }
}
