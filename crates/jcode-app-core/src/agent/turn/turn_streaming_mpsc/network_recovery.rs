use super::*;

fn publish_network_event(tx: &crate::stream_batching::BatchingSender, event: ServerEvent) {
    if tx.send(event).is_err() {
        crate::logging::debug("Client disconnected during network recovery");
    }
}

impl Agent {
    pub(super) async fn wait_for_network_recovery_mpsc(
        &mut self,
        tracker: &mut crate::network_retry::NetworkRecoveryTracker,
        reason: &str,
        error_detail: &str,
        offline_only: bool,
        has_partial_output: bool,
        event_tx: &crate::stream_batching::BatchingSender,
    ) -> NetworkRecoveryAction {
        use crate::network_retry::{NetworkRecoveryOutcome, NetworkWaitNotice};

        let cancel_signal = self.graceful_shutdown.clone();
        let cancel_fut = async move {
            cancel_signal.notified().await;
        };
        tokio::pin!(cancel_fut);

        let raw_tx = event_tx.unbatched();
        let mut rollback_emitted = false;
        let session_id = self.session.id().to_owned();

        let outcome = tracker
            .wait_for_recovery(
                offline_only,
                cancel_fut,
                |notice| {
                    if has_partial_output && !rollback_emitted {
                        rollback_emitted = true;
                        let (attempt, max) = match &notice {
                            NetworkWaitNotice::Offline { .. } => (1, 1),
                            NetworkWaitNotice::OnlineRetry { attempt, max, .. } => (*attempt, *max),
                        };
                        publish_network_event(event_tx, ServerEvent::RetryRollback { attempt, max });
                    }
                    match notice {
                        NetworkWaitNotice::Offline { listener_summary } => {
                            logging::warn(&format!(
                                "Network disconnect during turn for {}: {} ({}). Waiting for connectivity ({}).",
                                session_id, reason, error_detail, listener_summary
                            ));
                            publish_network_event(event_tx, ServerEvent::ConnectionPhase {
                                phase: crate::network_retry::waiting_for_network_connection_phase(
                                    &listener_summary,
                                ),
                            });
                            publish_network_event(event_tx, ServerEvent::StatusDetail {
                                detail: format!(
                                    "Network disconnected; waiting to reconnect ({})",
                                    listener_summary
                                ),
                            });
                        }
                        NetworkWaitNotice::OnlineRetry {
                            attempt,
                            max,
                            delay_secs,
                        } => {
                            logging::warn(&format!(
                                "Transient network error during turn for {}: {} ({}). Retrying in {}s ({}/{}).",
                                session_id, reason, error_detail, delay_secs, attempt, max
                            ));
                            publish_network_event(event_tx, ServerEvent::ConnectionPhase {
                                phase: crate::message::ConnectionPhase::Retrying { attempt, max }
                                    .to_string(),
                            });
                            publish_network_event(event_tx, ServerEvent::StatusDetail {
                                detail: format!(
                                    "Connection interrupted; retrying in {}s ({}/{})",
                                    delay_secs, attempt, max
                                ),
                            });
                        }
                    }
                },
                std::time::Duration::from_secs(20),
                || {
                    send_stream_keepalive_mpsc(&raw_tx);
                },
            )
            .await;

        match outcome {
            NetworkRecoveryOutcome::RestoredAfterOffline => {
                logging::info(&format!(
                    "Network connectivity restored for {}; automatically resuming turn",
                    self.session.id()
                ));
                publish_network_event(
                    event_tx,
                    ServerEvent::ConnectionPhase {
                        phase: crate::message::ConnectionPhase::Connecting.to_string(),
                    },
                );
                publish_network_event(
                    event_tx,
                    ServerEvent::StatusDetail {
                        detail: "Network restored; resuming...".to_string(),
                    },
                );
                NetworkRecoveryAction::Retry
            }
            NetworkRecoveryOutcome::RetryingWhileOnline { attempt, max } => {
                logging::info(&format!(
                    "Retrying turn for {} after transient network error ({}/{})",
                    self.session.id(),
                    attempt,
                    max
                ));
                publish_network_event(
                    event_tx,
                    ServerEvent::ConnectionPhase {
                        phase: crate::message::ConnectionPhase::Retrying { attempt, max }
                            .to_string(),
                    },
                );
                NetworkRecoveryAction::Retry
            }
            NetworkRecoveryOutcome::Cancelled => {
                logging::info(&format!(
                    "Turn cancelled while waiting for network recovery in {}",
                    self.session.id()
                ));
                NetworkRecoveryAction::Cancelled
            }
            NetworkRecoveryOutcome::OnlineRetryBudgetExhausted { .. } => {
                NetworkRecoveryAction::GiveUp
            }
        }
    }
}
