//! Read-only polling on a separate daemon stream, with disposable fallbacks.

use super::*;
use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::time::Duration;
use tokio::time::Instant;

const PRESENCE_TTL: Duration = Duration::from_secs(2);
const PING_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct DaemonUserConnections {
    pub(crate) session_ids: HashSet<String>,
    pub(crate) session_dirs: BTreeMap<String, String>,
}

#[derive(Default)]
pub(crate) struct DaemonControl {
    stream: Option<BufReader<Stream>>,
    persistent: bool,
    presence: Option<(Instant, DaemonUserConnections)>,
}

impl DaemonControl {
    async fn request(&mut self, socket: &Path, frame: Value, budget: Duration) -> Result<Value> {
        // A timed-out or canceled exchange may have consumed part of a reply.
        // Only put the stream back once a whole correlated reply was received.
        let previous = self.stream.take();
        let (reader, reply) = tokio::time::timeout(budget, async {
            let mut reader = match previous {
                Some(reader) => reader,
                None => BufReader::new(Stream::connect(socket).await?),
            };
            write_json_line(reader.get_mut(), &frame).await?;
            let mut line = String::new();
            if read_frame(&mut reader, &mut line).await? == 0 {
                anyhow::bail!("Daemon closed the control connection");
            }
            let reply: Value = serde_json::from_str(&line)?;
            anyhow::ensure!(reply["id"] == frame["id"], "Uncorrelated control response");
            Ok::<_, anyhow::Error>((reader, reply))
        })
        .await??;
        if self.persistent {
            self.stream = Some(reader);
        }
        Ok(reply)
    }

    async fn ping(&mut self, socket: &Path) -> Result<Value> {
        self.ping_with_timeout(socket, PING_TIMEOUT).await
    }

    async fn ping_with_timeout(&mut self, socket: &Path, timeout: Duration) -> Result<Value> {
        let reply = self
            .request(socket, serde_json::json!({"type":"ping", "id":0}), timeout)
            .await?;
        if reply["type"] != "pong" {
            self.stream = None;
            anyhow::bail!("Expected a daemon pong");
        }
        Ok(reply)
    }

    /// Only negotiate using old, universally supported Ping on a separate
    /// stream. Older daemons may close after Ping or after unknown requests.
    pub(super) async fn capabilities(&mut self, socket: &Path) -> Option<Vec<String>> {
        self.capabilities_with_timeout(socket, PING_TIMEOUT).await
    }

    pub(super) async fn capabilities_with_timeout(
        &mut self,
        socket: &Path,
        timeout: Duration,
    ) -> Option<Vec<String>> {
        self.persistent = true;
        let reply = self.ping_with_timeout(socket, timeout).await;
        let capabilities = reply.as_ref().ok().map(|reply| {
            reply["capabilities"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|cap| cap.as_str().map(str::to_string))
                .collect::<Vec<_>>()
        });
        self.persistent = capabilities.as_ref().is_some_and(|caps| {
            caps.iter()
                .any(|cap| cap == jcode_harness_api::PERSISTENT_BACKGROUND_TASKS_CAPABILITY)
        });
        if !self.persistent {
            self.stream = None;
        }
        if let Ok(reply) = reply {
            self.remember_presence(&reply);
        }
        capabilities
    }

    fn remember_presence(&mut self, reply: &Value) -> DaemonUserConnections {
        let session_ids =
            serde_json::from_value::<Vec<String>>(reply["user_connected_session_ids"].clone())
                .unwrap_or_default()
                .into_iter()
                .filter(|id| !id.is_empty())
                .collect::<HashSet<_>>();
        let session_dirs = serde_json::from_value::<BTreeMap<String, String>>(
            reply["user_connected_session_dirs"].clone(),
        )
        .unwrap_or_else(|_| {
            if !reply["user_connected_session_dirs"].is_null() {
                eprintln!("Harness presence probe ignored malformed session directories");
            }
            BTreeMap::new()
        })
        .into_iter()
        .filter(|(id, dir)| session_ids.contains(id) && !dir.trim().is_empty())
        .collect();
        let presence = DaemonUserConnections {
            session_ids,
            session_dirs,
        };
        self.presence = Some((Instant::now() + PRESENCE_TTL, presence.clone()));
        presence
    }

    /// Refresh only when demanded. A missing or failed reply never claims presence.
    pub(crate) async fn user_connections(&mut self, socket: &Path) -> DaemonUserConnections {
        if let Some((until, presence)) = &self.presence
            && Instant::now() < *until
        {
            return presence.clone();
        }
        let reply = self.ping(socket).await.unwrap_or_default();
        self.remember_presence(&reply)
    }

    pub(super) async fn background_tasks(
        &mut self,
        socket: &Path,
        session_id: &str,
        task_id: Option<&str>,
        cancel: bool,
    ) -> Result<Value> {
        let mut frame = serde_json::json!({
            "type": "background_tasks", "id": 1, "session_id": session_id,
            "task_id": task_id, "cancel": cancel,
        });
        if self.persistent && !cancel {
            frame["keep_open"] = Value::Bool(true);
        }
        let reply = self.request(socket, frame, Duration::from_secs(2)).await?;
        match reply["type"].as_str() {
            Some("background_tasks") if !cancel => Ok(reply),
            Some("done") if cancel => Ok(reply),
            Some("error") => anyhow::bail!(
                "{}",
                reply["message"]
                    .as_str()
                    .unwrap_or("Native task inspection failed")
            ),
            _ => anyhow::bail!("Unexpected response to background task inspection"),
        }
    }
}

pub(super) async fn daemon_side_questions(socket: &std::path::Path, request: &Value) -> ApiEvent {
    use jcode_harness_api::{ApiRequest, ClientFrame};
    use serde_json::json;

    let (message, reply_kind) = match serde_json::from_value::<ClientFrame>(request.clone())
        .map(|frame| frame.request)
    {
        Ok(ApiRequest::ListSideQuestions { parent_session_id })
            if !parent_session_id.trim().is_empty() =>
        {
            (
                json!({"type":"list_side_questions", "id":1, "parent_session_id":parent_session_id}),
                "side_questions",
            )
        }
        Ok(ApiRequest::GetSideQuestionHistory { session_id }) if !session_id.trim().is_empty() => (
            json!({"type":"get_side_question_history", "id":1, "session_id":session_id}),
            "side_question_history",
        ),
        Ok(ApiRequest::PromoteSideQuestion { session_id }) if !session_id.trim().is_empty() => (
            json!({"type":"promote_side_question", "id":1, "session_id":session_id}),
            "done",
        ),
        _ => {
            return ApiEvent::Error {
                code: ErrorCode::InvalidRequest,
                message: "Missing side-question session ID".into(),
            };
        }
    };
    let response = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let mut stream = Stream::connect(socket).await?;
        write_json_line(&mut stream, &message).await?;
        let mut line = String::new();
        read_frame(&mut BufReader::new(stream), &mut line).await?;
        let reply: Value = serde_json::from_str(&line)?;
        if reply["id"] != 1 {
            anyhow::bail!("Unexpected side-question reply ID");
        }
        match reply["type"].as_str() {
            Some(kind) if kind == reply_kind => match kind {
                "side_questions" => Ok(ApiEvent::SideQuestions {
                    topics: serde_json::from_value(reply["topics"].clone())?,
                }),
                "side_question_history" if reply["session_id"] == message["session_id"] => {
                    Ok(ApiEvent::History {
                        session_id: serde_json::from_value(reply["session_id"].clone())?,
                        messages: serde_json::from_value(reply["messages"].clone())?,
                        images: Vec::new(),
                    })
                }
                "done" => Ok(ApiEvent::Ok),
                _ => anyhow::bail!("Unexpected side-question reply session"),
            },
            Some("error") => anyhow::bail!(
                "{}",
                reply["message"]
                    .as_str()
                    .unwrap_or("Side-question request failed")
            ),
            _ => anyhow::bail!("Unexpected side-question reply"),
        }
    })
    .await;
    match response {
        Ok(Ok(event)) => event,
        Ok(Err(error)) => ApiEvent::Error {
            code: ErrorCode::Internal,
            message: error.to_string(),
        },
        Err(error) => ApiEvent::Error {
            code: ErrorCode::Internal,
            message: error.to_string(),
        },
    }
}

/// Read the daemon's existing credential-free account usage response.
pub(super) async fn daemon_account_usage(socket: &std::path::Path) -> ApiEvent {
    let (oauth, providers) =
        tokio::join!(daemon_oauth_usage(socket), daemon_provider_usage(socket));
    match oauth {
        ApiEvent::AccountUsage {
            anthropic, openai, ..
        } => ApiEvent::AccountUsage {
            anthropic,
            openai,
            providers,
        },
        _ if providers.is_some() => ApiEvent::AccountUsage {
            anthropic: Vec::new(),
            openai: Vec::new(),
            providers,
        },
        error => error,
    }
}

async fn account_report(socket: &Path, kind: &str) -> Result<Value> {
    let mut stream = Stream::connect(socket).await?;
    write_json_line(&mut stream, &serde_json::json!({"type": kind, "id": 1})).await?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    for frame in 0..2 {
        anyhow::ensure!(
            read_frame(&mut reader, &mut line).await? > 0,
            "Missing usage report"
        );
        let reply: Value = serde_json::from_str(&line)?;
        anyhow::ensure!(reply["id"] == 1, "Uncorrelated usage reply");
        if frame == 0 && reply["type"] == "ack" {
            continue;
        }
        anyhow::ensure!(reply["type"] == kind, "Unexpected usage reply");
        return Ok(reply);
    }
    anyhow::bail!("Missing usage report")
}

async fn daemon_provider_usage(
    socket: &std::path::Path,
) -> Option<Vec<jcode_harness_api::RemoteProviderUsage>> {
    tokio::time::timeout(std::time::Duration::from_secs(130), async {
        let reply = account_report(socket, "provider_usage").await.ok()?;
        serde_json::from_value(reply["providers"].clone()).ok()
    })
    .await
    .ok()
    .flatten()
}

async fn daemon_oauth_usage(socket: &std::path::Path) -> ApiEvent {
    let response = tokio::time::timeout(std::time::Duration::from_secs(130), async {
        let reply = account_report(socket, "account_usage").await?;
        Ok::<_, anyhow::Error>(ApiEvent::AccountUsage {
            anthropic: serde_json::from_value(reply["anthropic"].clone())?,
            openai: serde_json::from_value(reply["openai"].clone())?,
            providers: None,
        })
    })
    .await;
    match response {
        Ok(Ok(event)) => event,
        Ok(Err(_)) | Err(_) => ApiEvent::Error {
            code: ErrorCode::Internal,
            message: "Account usage is unavailable on this runtime".into(),
        },
    }
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn account_usage_forwards_only_typed_daemon_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let daemon = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut line = String::new();
            read_frame(&mut BufReader::new(&mut stream), &mut line)
                .await
                .unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            let reply = match request["type"].as_str().unwrap() {
                "account_usage" => serde_json::json!({"type":"account_usage","id":1,
                    "anthropic":[{"label":"work","email":null,"exhausted":false,"primary_label":null,
                    "five_hour_ratio":0.4,"secondary_label":null,"seven_day_ratio":null,
                    "resets_at":null,"error":null,"unrecognized":"discarded"}], "openai":[]}),
                "provider_usage" => {
                    serde_json::json!({"type":"provider_usage","id":1,"providers":[{
                    "provider_name":"Cursor", "models":false, "limits":[], "account":null,
                    "credits":{"state":"known","unit":"usd","balance":12.0}, "error":false}]})
                }
                other => panic!("unexpected request {other}"),
            };
            write_json_line(&mut stream, &serde_json::json!({"type":"ack", "id":1}))
                .await
                .unwrap();
            write_json_line(&mut stream, &reply).await.unwrap();
        }
    });
    let event = daemon_account_usage(&socket).await;
    daemon.await.unwrap();
    let ApiEvent::AccountUsage {
        anthropic,
        openai,
        providers,
    } = event
    else {
        panic!("expected account usage")
    };
    assert_eq!(anthropic[0].label, "work");
    assert_eq!(anthropic[0].five_hour_ratio, Some(0.4));
    assert!(openai.is_empty());
    let providers = providers.unwrap();
    assert_eq!(providers[0].credits.as_ref().unwrap().balance, Some(12.0));
    assert_eq!(providers[0].models, Some(false));
    assert_eq!(
        serde_json::to_value(&providers[0]).unwrap()["models"],
        false
    );
    assert!(
        serde_json::to_value(&anthropic[0])
            .unwrap()
            .get("unrecognized")
            .is_none()
    );
}

/// One-shot read of the routing configuration with live usage. Needs no
/// attached session, so a settings page can load before any session exists.
pub(super) async fn daemon_routing_view(socket: &std::path::Path) -> ApiEvent {
    let response = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let mut stream = Stream::connect(socket).await?;
        write_json_line(
            &mut stream,
            &serde_json::json!({"type":"routing_view", "id":1}),
        )
        .await?;
        let mut line = String::new();
        read_frame(&mut BufReader::new(stream), &mut line).await?;
        let reply: Value = serde_json::from_str(&line)?;
        anyhow::ensure!(reply["id"] == 1, "Unexpected routing view reply ID");
        match reply["type"].as_str() {
            Some("routing_view") => Ok(ApiEvent::RoutingView {
                view: serde_json::from_value(reply["view"].clone())?,
            }),
            Some("error") => anyhow::bail!(
                "{}",
                reply["message"].as_str().unwrap_or("Routing view failed")
            ),
            _ => anyhow::bail!("Unexpected routing view reply"),
        }
    })
    .await;
    match response {
        Ok(Ok(event)) => event,
        Ok(Err(error)) => ApiEvent::Error {
            code: ErrorCode::Internal,
            message: error.to_string(),
        },
        Err(error) => ApiEvent::Error {
            code: ErrorCode::Internal,
            message: error.to_string(),
        },
    }
}

/// Sets or clears one account's multiplier override and returns the updated
/// view. The daemon owns the config write, so a paired host behaves like the
/// local one.
pub(super) async fn daemon_set_routing_multiplier(
    socket: &std::path::Path,
    account: String,
    multiplier: Option<f64>,
) -> ApiEvent {
    let response = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let mut stream = Stream::connect(socket).await?;
        write_json_line(
            &mut stream,
            &serde_json::json!({
                "type": "set_routing_multiplier",
                "id": 1,
                "account": account,
                "multiplier": multiplier,
            }),
        )
        .await?;
        let mut line = String::new();
        read_frame(&mut BufReader::new(stream), &mut line).await?;
        let reply: Value = serde_json::from_str(&line)?;
        anyhow::ensure!(reply["id"] == 1, "Unexpected routing view reply ID");
        match reply["type"].as_str() {
            Some("routing_view") => Ok(ApiEvent::RoutingView {
                view: serde_json::from_value(reply["view"].clone())?,
            }),
            Some("error") => anyhow::bail!(
                "{}",
                reply["message"]
                    .as_str()
                    .unwrap_or("Routing multiplier failed")
            ),
            _ => anyhow::bail!("Unexpected routing view reply"),
        }
    })
    .await;
    match response {
        Ok(Ok(event)) => event,
        Ok(Err(error)) => ApiEvent::Error {
            code: ErrorCode::Internal,
            message: error.to_string(),
        },
        Err(error) => ApiEvent::Error {
            code: ErrorCode::Internal,
            message: error.to_string(),
        },
    }
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn routing_multiplier_roundtrips_over_the_daemon_socket() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let daemon = tokio::spawn(async move {
        for (multiplier, effective) in [(Some(20.0), 20.0), (None, 1.0)] {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut line = String::new();
            read_frame(&mut BufReader::new(&mut stream), &mut line)
                .await
                .unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["type"], "set_routing_multiplier");
            assert_eq!(request["account"], "claude:team");
            assert_eq!(request["multiplier"], serde_json::json!(multiplier));
            let view = serde_json::json!({
                "mode": "auto",
                "paid": "off",
                "accounts": [{
                    "id": "claude:team",
                    "kind": "subscription",
                    "on_limit": "switch",
                    "capacity": {
                        "multiplier": effective,
                        "effective_scale": effective,
                        "scale_source": "plan default",
                        "use_or_lose": false
                    }
                }]
            });
            write_json_line(
                &mut stream,
                &serde_json::json!({"type": "routing_view", "id": 1, "view": view}),
            )
            .await
            .unwrap();
        }
    });

    for (multiplier, expected) in [(Some(20.0), 20.0), (None, 1.0)] {
        let ApiEvent::RoutingView { view } =
            daemon_set_routing_multiplier(&socket, "claude:team".into(), multiplier).await
        else {
            panic!("expected routing view");
        };
        assert_eq!(
            view.accounts[0].capacity.as_ref().unwrap().multiplier,
            expected
        );
    }
    daemon.await.unwrap();
}

pub(super) async fn daemon_draft_models(socket: &std::path::Path) -> ApiEvent {
    let query = async {
        let mut stream = Stream::connect(socket).await?;
        write_json_line(
            &mut stream,
            &serde_json::json!({"type":"comm_list_models", "id":1, "session_id":""}),
        )
        .await?;
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        while read_frame(&mut reader, &mut line).await? != 0 {
            let reply: Value = serde_json::from_str(&line)?;
            if reply["id"] != 1 {
                continue;
            }
            match reply["type"].as_str() {
                Some("comm_list_models_response") => {
                    return Ok(ApiEvent::DraftModels {
                        current: reply["current_model"].as_str().map(str::to_owned),
                        routes: if reply["model_routes"].is_null() {
                            Vec::new()
                        } else {
                            serde_json::from_value(reply["model_routes"].clone())?
                        },
                    });
                }
                Some("error") => anyhow::bail!(
                    "{}",
                    reply["message"].as_str().unwrap_or("catalog unavailable")
                ),
                _ => {}
            }
        }
        anyhow::bail!("daemon closed before returning the draft catalog")
    };
    match tokio::time::timeout(std::time::Duration::from_secs(4), query).await {
        Ok(Ok(event)) => event,
        Ok(Err(error)) => ApiEvent::Error {
            code: ErrorCode::Internal,
            message: error.to_string(),
        },
        Err(_) => ApiEvent::Error {
            code: ErrorCode::Internal,
            message: "Draft model catalog timed out".into(),
        },
    }
}

/// One-shot read of the skills a new session in `working_dir` would offer.
/// Needs no session, so a draft lists the runtime machine's own skills.
pub(super) async fn daemon_draft_skills(
    socket: &std::path::Path,
    working_dir: Option<String>,
) -> ApiEvent {
    let query = async {
        let mut stream = Stream::connect(socket).await?;
        let mut request = serde_json::json!({"type": "list_skills", "id": 1});
        if let Some(dir) = working_dir {
            request["working_dir"] = Value::String(dir);
        }
        write_json_line(&mut stream, &request).await?;
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        while read_frame(&mut reader, &mut line).await? != 0 {
            let reply: Value = serde_json::from_str(&line)?;
            if reply["id"] != 1 {
                continue;
            }
            match reply["type"].as_str() {
                Some("skill_list") => {
                    return Ok(ApiEvent::DraftSkills {
                        skills: serde_json::from_value(reply["skills"].clone())?,
                    });
                }
                Some("error") => anyhow::bail!(
                    "{}",
                    reply["message"]
                        .as_str()
                        .unwrap_or("skill list unavailable")
                ),
                _ => {}
            }
        }
        anyhow::bail!("daemon closed before returning the skill list")
    };
    match tokio::time::timeout(std::time::Duration::from_secs(4), query).await {
        Ok(Ok(event)) => event,
        Ok(Err(error)) => ApiEvent::Error {
            code: ErrorCode::Internal,
            message: error.to_string(),
        },
        Err(_) => ApiEvent::Error {
            code: ErrorCode::Internal,
            message: "Draft skill list timed out".into(),
        },
    }
}
#[cfg(all(test, unix))]
#[tokio::test]
async fn draft_skills_relays_the_folder_and_the_daemon_listing() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let daemon = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut line = String::new();
        read_frame(&mut BufReader::new(&mut stream), &mut line)
            .await
            .unwrap();
        let request: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(request["type"], "list_skills");
        assert_eq!(request["working_dir"], "/work/project");
        let reply = serde_json::json!({"type": "skill_list", "id": 1,
            "skills": [{"name": "work-review", "description": "Review", "mode": false}]});
        write_json_line(&mut stream, &reply).await.unwrap();
    });
    let event = daemon_draft_skills(&socket, Some("/work/project".into())).await;
    daemon.await.unwrap();
    let ApiEvent::DraftSkills { skills } = event else {
        panic!("expected draft skills, got {event:?}")
    };
    assert_eq!(skills[0]["name"], "work-review");
}
