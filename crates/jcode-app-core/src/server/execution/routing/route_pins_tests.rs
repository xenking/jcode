use super::*;
use crate::message::{Message, StreamEvent, ToolDefinition};
use crate::provider::{EventStream, ModelRoute};
use jcode_provider_core::SpeedMode;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Debug, PartialEq, Eq)]
struct Served {
    instance: usize,
    model: String,
    account: Option<String>,
}

#[derive(Default)]
struct Fixture {
    model: Mutex<String>,
    account: Mutex<Option<String>>,
    speed: Mutex<SpeedMode>,
    effort: Mutex<Option<String>>,
    next_instance: Arc<AtomicUsize>,
    instance: usize,
    served: Arc<Mutex<Vec<Served>>>,
}

#[async_trait::async_trait]
impl Provider for Fixture {
    async fn complete(
        &self,
        _: &[Message],
        _: &[ToolDefinition],
        _: &str,
        _: Option<&str>,
    ) -> Result<EventStream> {
        let account = self.serving_api_key_account();
        self.served.lock().unwrap().push(Served {
            instance: self.instance,
            model: self.model(),
            account: account.clone(),
        });
        if account.as_deref() == Some("fixture:spare") {
            bail!("HTTP 429: usage_limit_reached for this account");
        }
        Ok(Box::pin(futures::stream::iter([
            Ok(StreamEvent::TextDelta("fixture reply".into())),
            Ok(StreamEvent::MessageEnd { stop_reason: None }),
        ])))
    }

    fn name(&self) -> &str {
        "Fixture"
    }

    fn model(&self) -> String {
        self.model.lock().unwrap().clone()
    }

    fn model_routes(&self) -> Vec<ModelRoute> {
        vec![ModelRoute {
            model: "future-model".into(),
            provider: self.name().into(),
            api_method: "openai-compatible:fixture".into(),
            available: true,
            detail: String::new(),
            cheapness: None,
            usage: None,
            speed_options: vec![],
            reasoning_efforts: None,
            account: None,
            icon: None,
        }]
    }

    fn set_route_selection(&self, selection: &RouteSelection) -> Result<()> {
        self.model.lock().unwrap().clone_from(&selection.model);
        Ok(())
    }

    fn set_api_key_account(&self, label: Option<&str>) -> Result<()> {
        ensure!(
            matches!(label, Some("chosen" | "spare")),
            "Unknown fixture account"
        );
        *self.account.lock().unwrap() = label.map(|label| format!("fixture:{label}"));
        Ok(())
    }

    fn serving_api_key_account(&self) -> Option<String> {
        self.account.lock().unwrap().clone()
    }

    fn set_speed_mode(&self, mode: SpeedMode) -> Result<()> {
        ensure!(mode != SpeedMode::Ultrafast, "Ultrafast not supported");
        *self.speed.lock().unwrap() = mode;
        Ok(())
    }
    fn speed_mode(&self) -> SpeedMode {
        *self.speed.lock().unwrap()
    }
    fn speed_route_identity(&self) -> Option<String> {
        self.serving_api_key_account()
    }
    fn reasoning_effort(&self) -> Option<String> {
        self.effort.lock().unwrap().clone()
    }
    fn set_reasoning_effort(&self, value: &str) -> Result<()> {
        *self.effort.lock().unwrap() = Some(value.to_string());
        Ok(())
    }

    fn fork(&self) -> Arc<dyn Provider> {
        Arc::new(Self {
            instance: self.next_instance.fetch_add(1, Ordering::Relaxed) + 1,
            next_instance: Arc::clone(&self.next_instance),
            served: Arc::clone(&self.served),
            ..Self::default()
        })
    }
}

#[tokio::test]
async fn pinned_turn_settings_follow_one_session_and_the_exact_credential_only() {
    use RoutingRoutePinScope::{Server, Session};
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let session = || {
        let provider = Arc::new(Fixture {
            model: Mutex::new("future-model".into()),
            account: Mutex::new(Some("fixture:chosen".into())),
            ..Fixture::default()
        });
        Agent::new(provider, crate::tool::Registry::empty())
    };
    let mut a = session();
    let mut b = session();
    let mut pin = RoutingRoutePin {
        model: "future-model".into(),
        provider: "Fixture".into(),
        api_method: "openai-compatible:fixture".into(),
        account: "fixture:chosen".into(),
        scope: Session,
        expires_at: None,
    };
    let inspect = |agent: &mut Agent, pin: &RoutingRoutePin| {
        let turn = ActiveTurn::start(agent, pin).unwrap();
        let provider = turn.0.provider_handle();
        (provider.speed_mode(), provider.reasoning_effort())
    };
    a.set_reasoning_effort("high").unwrap();
    a.set_speed_mode(SpeedMode::Fast).unwrap();
    b.set_reasoning_effort("low").unwrap();
    assert_eq!(
        inspect(&mut a, &pin),
        (SpeedMode::Fast, Some("high".into()))
    );
    assert_eq!(
        inspect(&mut b, &pin),
        (SpeedMode::Standard, Some("low".into()))
    );
    a.set_speed_mode(SpeedMode::Standard).unwrap();
    a.set_reasoning_effort("medium").unwrap();
    assert_eq!(
        inspect(&mut a, &pin),
        (SpeedMode::Standard, Some("medium".into()))
    );
    a.set_speed_mode(SpeedMode::Fast).unwrap();
    pin.scope = Server;
    assert_eq!(inspect(&mut a, &pin), (SpeedMode::Standard, None));
    pin.scope = Session;
    pin.account = "fixture:spare".into();
    assert_eq!(inspect(&mut a, &pin), (SpeedMode::Standard, None));
    assert_eq!(a.provider_handle().speed_mode(), SpeedMode::Fast);
    assert_eq!(
        a.provider_handle().serving_api_key_account().as_deref(),
        Some("fixture:chosen")
    );
}

#[test]
fn exact_route_pins_persist_expire_and_never_allow_an_unprivileged_server_change() {
    use RoutingIntentAction::*;
    use RoutingRoutePinScope::{Server, Session};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("route-pins.json");
    let provider = Fixture::default();
    let apply = |at, session, can_change_server, action| {
        apply_at(&path, at, session, &provider, can_change_server, action)
    };
    let global = PinRouteForServer {
        model: "future-model".into(),
        provider: "Fixture".into(),
        api_method: "openai-compatible:fixture".into(),
        account: "fixture:chosen".into(),
        duration_secs: 100,
    };
    assert!(apply(100, "first", false, global.clone()).is_err());
    assert!(!path.exists());
    let held = apply(100, "first", true, global).unwrap().unwrap();
    assert_eq!((held.scope, held.expires_at), (Server, Some(200)));
    let pinned = apply(
        101,
        "first",
        false,
        PinRoute {
            model: "future-model".into(),
            provider: String::new(),
            api_method: "openai-compatible:fixture".into(),
            account: "fixture:spare".into(),
            duration_secs: Some(10),
        },
    )
    .unwrap()
    .unwrap();
    assert_eq!(pinned.provider, "Fixture");
    assert_eq!((pinned.scope, pinned.expires_at), (Session, Some(111)));
    assert_eq!(
        apply(110, "first", false, RoutePinStatus).unwrap(),
        Some(pinned)
    );
    assert_eq!(
        apply(110, "sibling", false, RoutePinStatus).unwrap(),
        Some(held.clone())
    );
    assert_eq!(
        apply(111, "first", false, RoutePinStatus).unwrap(),
        Some(held.clone())
    );
    assert!(apply(199, "first", false, UnpinRouteForServer).is_err());
    assert_eq!(
        apply(199, "sibling", false, RoutePinStatus).unwrap(),
        Some(held)
    );
    assert_eq!(apply(200, "first", false, RoutePinStatus).unwrap(), None);
    assert_eq!(provider.serving_api_key_account(), None);
    assert!(provider.served.lock().unwrap().is_empty());
}

#[test]
fn shadow_router_uses_exact_pin_reuses_its_runtime_and_refuses_fallback() {
    use RoutingIntentAction::*;
    let _env = crate::storage::lock_test_env();
    let dir = tempfile::tempdir().unwrap();
    let previous = jcode_env::var_os("JCODE_HOME");
    crate::env::set_var("JCODE_HOME", dir.path());
    struct Restore(Option<std::ffi::OsString>);
    impl Drop for Restore {
        fn drop(&mut self) {
            if let Some(previous) = self.0.take() {
                crate::env::set_var("JCODE_HOME", previous);
            } else {
                crate::env::remove_var("JCODE_HOME");
            }
            crate::config::Config::invalidate_cache();
        }
    }
    let _restore = Restore(previous);
    std::fs::write(
        dir.path().join("config.toml"),
        "[routing]\nmode = 'shadow'\n",
    )
    .unwrap();
    crate::config::Config::invalidate_cache();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            use super::super::turn_failover::process_message_with_server_failover;
            let base = Arc::new(Fixture {
                model: Mutex::new("selected-model".into()),
                ..Fixture::default()
            });
            let session =
                crate::session::Session::create_with_id("test-exact-pin".into(), None, None);
            let agent = Arc::new(tokio::sync::Mutex::new(Agent::new_with_session(
                base.clone(),
                crate::tool::Registry::empty(),
                session,
                None,
            )));
            let set = |account: &str| {
                apply(
                    "test-exact-pin",
                    base.as_ref(),
                    true,
                    PinRoute {
                        model: "future-model".into(),
                        provider: "Fixture".into(),
                        api_method: "openai-compatible:fixture".into(),
                        account: account.into(),
                        duration_secs: None,
                    },
                )
            };
            set("fixture:chosen").unwrap();
            let (events, _rx) = tokio::sync::mpsc::unbounded_channel();
            let send = |prompt: &'static str| {
                process_message_with_server_failover(
                    agent.clone(),
                    prompt,
                    vec![],
                    None,
                    events.clone(),
                    true,
                )
            };
            send("first fixture turn").await.unwrap();
            send("second fixture turn").await.unwrap();
            {
                let observed = base.served.lock().unwrap();
                assert_eq!(observed.len(), 2);
                assert_eq!(observed[0], observed[1]);
                assert_eq!(observed[0].model, "future-model");
                assert_eq!(observed[0].account.as_deref(), Some("fixture:chosen"));
            }
            assert_eq!(agent.lock().await.provider_model(), "selected-model");
            set("fixture:spare").unwrap();
            let error = send("rate limited fixture turn").await.unwrap_err();
            assert!(error.is::<PinFailure>(), "{error:#}");
            let observed = base.served.lock().unwrap();
            assert_eq!(observed.len(), 3);
            assert_eq!(observed[2].account.as_deref(), Some("fixture:spare"));
        });
}
