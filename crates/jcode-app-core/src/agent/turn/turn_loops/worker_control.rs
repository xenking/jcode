use super::*;
use crate::protocol::SwarmWorkerControl;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

static MAILBOX: Mutex<()> = Mutex::new(());

#[derive(serde::Deserialize, serde::Serialize)]
struct PendingControl {
    id: String,
    control: SwarmWorkerControl,
    #[serde(default)]
    requester: Option<String>,
}

fn path(session_id: &str) -> Result<PathBuf> {
    anyhow::ensure!(
        !session_id.is_empty()
            && session_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "Invalid worker session ID"
    );
    Ok(crate::storage::jcode_dir()?
        .join("pending-worker-controls")
        .join(format!("{session_id}.json")))
}

fn read(path: &Path) -> Result<Vec<PendingControl>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error.into()),
    }
}

fn update(session_id: &str, change: impl FnOnce(&mut Vec<PendingControl>) -> bool) -> Result<()> {
    let path = path(session_id)?;
    let _guard = MAILBOX.lock().unwrap_or_else(|error| error.into_inner());
    let mut pending = read(&path)?;
    if !change(&mut pending) {
        return Ok(());
    }
    if pending.is_empty() {
        std::fs::remove_file(path)?;
    } else {
        crate::storage::write_json(&path, &pending)?;
    }
    Ok(())
}

pub(crate) fn schedule(
    session_id: &str,
    requester: &str,
    control: SwarmWorkerControl,
) -> Result<()> {
    update(session_id, |pending| {
        pending.retain(|entry| !same_kind(&entry.control, &control));
        pending.push(PendingControl {
            id: uuid::Uuid::new_v4().to_string(),
            control,
            requester: Some(requester.to_owned()),
        });
        true
    })
}

pub(crate) fn discard(session_id: &str, control: &SwarmWorkerControl) -> Result<()> {
    update(session_id, |pending| {
        remove_matching(pending, |entry| same_kind(&entry.control, control))
    })
}

fn same_kind(a: &SwarmWorkerControl, b: &SwarmWorkerControl) -> bool {
    std::mem::discriminant(a) == std::mem::discriminant(b)
}

fn remove_matching(
    pending: &mut Vec<PendingControl>,
    matches: impl Fn(&PendingControl) -> bool,
) -> bool {
    let len = pending.len();
    pending.retain(|entry| !matches(entry));
    pending.len() != len
}

pub(crate) fn pending_model(session_id: &str) -> Option<String> {
    match path(session_id).and_then(|path| read(&path)) {
        Ok(pending) => pending.into_iter().find_map(|entry| match entry.control {
            SwarmWorkerControl::SetModel { model, .. } => Some(model),
            SwarmWorkerControl::Compact => None,
        }),
        Err(error) => {
            logging::warn(&format!(
                "Cannot read pending worker model for {session_id}: {error}"
            ));
            None
        }
    }
}

pub(crate) fn validate_model(model: &str) -> Result<()> {
    let agents = &crate::config::config().agents;
    agents
        .validate_swarm_model_request(Some(model))
        .map_err(anyhow::Error::msg)?;
    agents
        .validate_spawn_allowed_model(Some(model))
        .map_err(anyhow::Error::msg)
}

pub(crate) fn current_model(provider: &dyn crate::provider::Provider, requested: &str) -> bool {
    let current = crate::provider_identity::model_label(provider);
    if requested == current {
        return true;
    }
    let Some((prefix, model)) = requested.split_once(':') else {
        return false;
    };
    if model != current {
        return false;
    }
    if let Some((_, method, _)) = provider.direct_openai_compatible_route_parts() {
        return prefix == method;
    }
    if let Some(label) = provider.oauth_account_label() {
        return prefix
            .strip_suffix(&format!("@{label}"))
            .is_some_and(|method| {
                matches!(
                    (provider.name(), method),
                    ("Claude", "claude-oauth") | ("OpenAI", "openai-oauth")
                )
            });
    }
    use jcode_provider_core::{ActiveProvider, ResolvedCredential};
    match jcode_provider_core::AuthRoute::parse_explicit_credential_prefix(prefix) {
        Some(route) => {
            let family = match route.provider {
                jcode_provider_core::DualAuthProvider::Anthropic => ActiveProvider::Claude,
                jcode_provider_core::DualAuthProvider::OpenAI => ActiveProvider::OpenAI,
            };
            let credential = match route.mode {
                jcode_provider_core::AuthMode::ApiKey => ResolvedCredential::ApiKey,
                jcode_provider_core::AuthMode::Oauth => ResolvedCredential::Oauth,
            };
            jcode_provider_core::parse_provider_hint(provider.name()) == Some(family)
                && provider.active_resolved_credential() == Some(credential)
        }
        None => jcode_provider_core::parse_provider_hint(prefix)
            .zip(jcode_provider_core::parse_provider_hint(provider.name()))
            .is_some_and(|(requested, active)| requested == active),
    }
}

fn send(event_tx: Option<&crate::stream_batching::BatchingSender>, event: ServerEvent) {
    if let Some(event_tx) = event_tx
        && event_tx.send(event).is_err()
    {
        logging::debug("Worker control event receiver disconnected");
    }
}

impl Agent {
    pub(crate) fn switch_session_model(&mut self, model: &str) -> Result<()> {
        self.finish_turn_failover();
        self.set_model(model)?;
        self.reset_provider_session();
        self.unlock_tools();
        Ok(())
    }

    pub(crate) fn apply_worker_model(&mut self, model: &str, effort: Option<&str>) -> Result<bool> {
        validate_model(model)?;
        let restored = self.finish_turn_failover();
        if effort.is_none() && current_model(self.provider.as_ref(), model) {
            return Ok(restored);
        }
        self.mark_swarm_worker()?;
        let effort = self.preview_swarm_retune(model, effort)?;
        self.switch_session_model(model)?;
        if let Some(effort) = effort.as_deref() {
            self.set_reasoning_effort(effort)?;
        }
        self.enforce_worker_request()?;
        self.persist_current_reasoning_effort()?;
        Ok(true)
    }

    pub(crate) fn current_model_changed_event(&self) -> ServerEvent {
        ServerEvent::ModelChanged {
            id: 0,
            model: self.provider_model(),
            provider_name: Some(self.provider_name()),
            context_window: Some(self.provider_context_window() as u64),
            error: None,
            resolved_credential: self.active_resolved_credential(),
            provider_oauth_email: crate::provider_identity::provider_oauth_email(
                self.provider.as_ref(),
            ),
            provider_oauth_masked_email: crate::provider_identity::provider_oauth_masked_email(
                self.provider.as_ref(),
            ),
            provider_oauth_account_label: self.provider.serving_oauth_account_label(),
            reasoning_effort: self.provider_reasoning_effort(),
        }
    }

    pub(crate) async fn prepare_worker_request_boundary(
        &mut self,
        event_tx: Option<&crate::stream_batching::BatchingSender>,
        guard: &crate::turn_cancel_registry::ActiveTurnGuard,
    ) -> Result<bool> {
        let repaired = self.repair_missing_tool_outputs();
        if repaired > 0 {
            logging::warn(&format!(
                "Recovered {repaired} missing tool output(s) before API call"
            ));
        }
        self.apply_worker_request_controls(event_tx, guard).await?;
        if guard.stop_intent() != crate::turn_cancel_registry::StopIntent::Abort
            && !self.turn_failover.as_ref().is_some_and(|state| {
                matches!(
                    state.provider_session,
                    crate::agent::TurnProviderSession::Restore(_)
                )
            })
        {
            crate::agent::pending_model_switch::apply(self, None);
        }
        Ok(guard.stop_intent() != crate::turn_cancel_registry::StopIntent::Abort)
    }

    async fn apply_worker_request_controls(
        &mut self,
        event_tx: Option<&crate::stream_batching::BatchingSender>,
        guard: &crate::turn_cancel_registry::ActiveTurnGuard,
    ) -> Result<()> {
        if !self.is_swarm_worker() {
            return Ok(());
        }
        let session_id = self.session_id().to_owned();
        let path = path(&session_id)?;
        while let Some(entry) = read(&path)?.into_iter().next() {
            let compaction = self.registry.compaction();
            {
                let mut manager = compaction.write().await;
                self.wait_for_request_compaction(&mut manager).await?;
            }
            if guard.stop_intent() == crate::turn_cancel_registry::StopIntent::Abort {
                break;
            }
            // Re-read after waiting: a request may have been superseded during compaction.
            if !read(&path)?
                .first()
                .is_some_and(|current| current.id == entry.id)
            {
                continue;
            }
            let result = match entry.control {
                SwarmWorkerControl::SetModel { model, effort } => self
                    .apply_worker_model(&model, effort.as_deref())
                    .map(|changed| {
                        if changed {
                            send(event_tx, self.current_model_changed_event());
                        }
                    }),
                SwarmWorkerControl::Compact => {
                    let (message, started) = self.request_manual_compaction();
                    if started {
                        send(
                            event_tx,
                            ServerEvent::CompactionStarted {
                                trigger: "manual".into(),
                                pre_tokens: 0,
                            },
                        );
                        let mut manager = compaction.write().await;
                        self.wait_for_request_compaction(&mut manager).await?;
                        self.persist_compaction_checkpoint(&manager)?;
                        manager
                            .take_compaction_error()
                            .map_or(Ok(()), |error| Err(anyhow::anyhow!(error)))
                    } else {
                        Err(anyhow::anyhow!(message))
                    }
                }
            };
            update(&session_id, |pending| {
                remove_matching(pending, |current| current.id == entry.id)
            })?;
            crate::bus::Bus::global().publish(crate::bus::BusEvent::SessionProviderChanged {
                session_id: session_id.clone(),
            });
            if let Err(error) = result {
                let detail = format!("Scheduled worker control could not apply: {error}");
                self.record_swarm_worker_notice(&detail);
                send(event_tx, ServerEvent::StatusDetail { detail });
                if let Some(requester) = entry.requester {
                    crate::bus::Bus::global().publish(crate::bus::BusEvent::WorkerControlFailed {
                        requester,
                        worker: session_id.clone(),
                        message: crate::util::truncate_str(
                            &error.to_string().replace('\n', " "),
                            240,
                        )
                        .to_owned(),
                    });
                }
            }
        }
        Ok(())
    }
}
