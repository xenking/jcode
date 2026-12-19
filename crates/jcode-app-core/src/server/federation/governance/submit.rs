use std::sync::Arc;

use anyhow::{Result, anyhow};
use jcode_federation_types::{
    DaemonId, Digest, MessageId, OpId, RefusalKind, Reply as InboxReply,
    governance::{
        Command, Effect, MissionKey, Receipt, Refusal, RemoteStop, SeatSelector, SeatStatus,
        SubmitOutcome, derived_id, payload_digest,
    },
};

use super::super::inbox::Delivery;
use super::{Credential, Governance, projection::seat_id, refused_submit, store::Claim};
use crate::server::{live_turn::wake_input, update_member_status};

const MAX_MESSAGE: usize = 64 * 1024;

impl Governance {
    pub(super) async fn submit(
        &self,
        credential: Credential,
        op: OpId,
        seat: SeatSelector,
        command: Command,
    ) -> Result<SubmitOutcome> {
        let _write = self.writes.lock().await;
        let refused = |reason| refused_submit(Some(op), reason);
        let Some((policy, principal)) = self.authority(credential)? else {
            return Ok(refused(Refusal::NotVisible));
        };
        let Some(native) = self.scope(&policy, &principal, seat.swarm)? else {
            return Ok(refused(Refusal::NotVisible));
        };
        if matches!(&command, Command::Start {}) {
            return Ok(refused(Refusal::StartUnavailable));
        }
        if matches!(&command, Command::Restore {}) {
            return Ok(refused(Refusal::RestoreUnavailable));
        }
        if let Command::Send { text } = &command
            && (text.trim().is_empty() || text.len() > MAX_MESSAGE)
        {
            return Ok(refused(Refusal::InvalidCommand));
        }

        let service = &principal.service;
        let payload = payload_digest(&(seat, &command))?;
        let sender = DaemonId::from_bytes(*payload_digest(&("governance", service))?.as_bytes());
        let stop_key = stop_key(service, op);
        let prior = self.store.claim(service, op)?;
        if let Some(claim) = &prior {
            if claim.payload != payload {
                return Ok(refused(Refusal::OpConflict));
            }
            if let Some(receipt) = &claim.receipt {
                return Ok(SubmitOutcome::Receipt(receipt.clone()));
            }
            if let InboxReply::Receipt(receipt) = self.inbox.receipt(sender, op) {
                return Ok(SubmitOutcome::Receipt(Receipt {
                    op,
                    seat,
                    effect: Effect::MessageAccepted {
                        message: receipt.message,
                    },
                }));
            }
            if matches!(command, Command::Stop {})
                && crate::turn_activity::governance_stop_committed(stop_key)?
            {
                return Ok(SubmitOutcome::Receipt(Receipt {
                    op,
                    seat,
                    effect: Effect::StopAccepted {
                        stopped: None,
                        detail: None,
                    },
                }));
            }
        }

        let local = {
            let members = Arc::clone(&self.swarm.members).read_owned().await;
            let session = members.values().find_map(|member| {
                (native.is_some()
                    && member.swarm_id.as_deref() == native
                    && seat_id(seat.swarm, &member.session_id) == seat.seat)
                    .then(|| member.session_id.clone())
            });
            session.map(|session| (members, session))
        };
        let Some((members, session)) = local else {
            drop(_write);
            return self
                .submit_remote(credential, op, seat, command, payload, prior.is_some())
                .await;
        };
        if matches!(command, Command::Send { .. }) && crate::turn_activity::stop_state(&session)? {
            return Ok(refused(Refusal::SeatStopped));
        }
        if prior.is_none() {
            self.store.save_claim(
                service,
                op,
                &Claim {
                    payload,
                    receipt: None,
                },
            )?;
        }

        let effect = match command {
            Command::Send { text } => {
                let delivery = Delivery {
                    message: MessageId::derive(sender, op),
                    session: session.parse()?,
                    input: wake_input(&format!("Governance message from {service}: {text}"), None),
                };
                let inbox = Arc::clone(&self.inbox);
                let reply = tokio::task::spawn_blocking(move || {
                    // Membership cannot change between target resolution and
                    // the durable inbox commit.
                    let _members = members;
                    inbox.accept_delivery(sender, op, payload, || Ok(delivery))
                })
                .await?;
                match reply {
                    InboxReply::Receipt(receipt) => Effect::MessageAccepted {
                        message: receipt.message,
                    },
                    InboxReply::Refused(reason) if reason.kind == RefusalKind::OpConflict => {
                        return Ok(refused(Refusal::OpConflict));
                    }
                    _ => return Ok(SubmitOutcome::Unknown { op }),
                }
            }
            Command::Stop {} => {
                let stop = crate::turn_activity::global().governance_stop(&session, stop_key)?;
                if let Some(stop) = stop {
                    crate::turn_cancel_registry::mark_interruption(
                        &session,
                        crate::turn_cancel_registry::TurnInterruptionReason::Cancel,
                    );
                    let cancelled = crate::turn_cancel_registry::force_stop(&session);
                    let active = crate::server::swarm::cancel_active_turns(&session);
                    if !cancelled && active == 0 {
                        crate::logging::debug("governance stop fenced a seat with no active turn");
                    }
                    crate::server::reload_recovery::cancel(&session)?;
                    crate::server::live_turn::deferred_wake::cancel_deferred_wakes(&session)?;
                    drop(members);
                    update_member_status(
                        &session,
                        "stopped",
                        Some("Stopped by governance".into()),
                        &self.swarm.members,
                        &self.swarm.swarms_by_id,
                        Some(&self.swarm.event_history),
                        Some(&self.swarm.event_counter),
                        Some(&self.swarm.event_tx),
                    )
                    .await;
                    drop(stop);
                }
                // Publish executor roster proof only once the stopped turn has
                // finished; an observed bound seat still waits for its
                // executor's proof.
                let stopped = session;
                tokio::spawn(async move {
                    crate::turn_activity::global()
                        .wait_until_idle(&stopped)
                        .await;
                    crate::logging::debug(
                        "federation governance stop records executor roster proof",
                    );
                    crate::server::harness_listener::federation::roster::publish_local_stop(vec![
                        stopped,
                    ])
                    .await;
                });
                Effect::StopAccepted {
                    stopped: None,
                    detail: None,
                }
            }
            Command::Start {} | Command::Restore {} => {
                return Err(anyhow!("unauthorized lifecycle command reached submit"));
            }
        };
        let receipt = Receipt { op, seat, effect };
        self.store.save_claim(
            service,
            op,
            &Claim {
                payload,
                receipt: Some(receipt.clone()),
            },
        )?;
        Ok(SubmitOutcome::Receipt(receipt))
    }

    /// A seat this daemon roots but another daemon hosts. Send follows the
    /// coordinator's direct-message path under one deterministic remote
    /// operation ID, so a retry after a dropped link delivers once. Stop uses
    /// the federation stop a coordinator's `swarm stop` uses and reports
    /// whether host proof is already in hand.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn submit_remote(
        &self,
        credential: Credential,
        op: OpId,
        seat: SeatSelector,
        command: Command,
        payload: Digest,
        had_prior: bool,
    ) -> Result<SubmitOutcome> {
        let _write = self.writes.lock().await;
        let Some((policy, principal)) = self.authority(credential)? else {
            return Ok(refused_submit(Some(op), Refusal::NotVisible));
        };
        let Some(native) = self.scope(&policy, &principal, seat.swarm)? else {
            return Ok(refused_submit(Some(op), Refusal::NotVisible));
        };
        let service = &principal.service;
        // `submit` checked the claim before it released this gate. Recheck
        // here so concurrent submits reusing an operation ID cannot both
        // treat it as absent or overwrite another payload's claim.
        let had_prior = match self.store.claim(service, op)? {
            Some(claim) => {
                if claim.payload != payload {
                    return Ok(refused_submit(Some(op), Refusal::OpConflict));
                }
                if let Some(receipt) = claim.receipt {
                    return Ok(SubmitOutcome::Receipt(receipt));
                }
                true
            }
            None => had_prior,
        };
        let refuse = |reason: Refusal, prior: bool| {
            if prior {
                SubmitOutcome::Unknown { op }
            } else {
                refused_submit(Some(op), reason)
            }
        };
        let Some(native) = native else {
            return Ok(refuse(Refusal::NotVisible, had_prior));
        };
        self.refresh_remote();
        let sessions = self.sessions_for(native).await;
        let Some((coordinator, remote, status)) = self.remote.find(seat.seat, &sessions) else {
            return Ok(refuse(Refusal::NotVisible, had_prior));
        };
        let stopped = matches!(status, SeatStatus::Stopped)
            || matches!(remote.stop.as_ref(), Some(RemoteStop::Pending));
        match command {
            Command::Send { text } => {
                if stopped {
                    return Ok(refuse(Refusal::SeatStopped, had_prior));
                }
                let Some(link) = crate::server::harness_listener::federation::linked_target(
                    &coordinator,
                    &remote.address,
                ) else {
                    return Ok(refuse(Refusal::Unavailable, had_prior));
                };
                if !had_prior {
                    self.store.save_claim(
                        service,
                        op,
                        &Claim {
                            payload,
                            receipt: None,
                        },
                    )?;
                }
                let remote_op =
                    derived_id("governance-dm", &[&service.to_string(), &op.to_string()]);
                // Do not hold the daemon-wide mutation gate through a remote
                // retry loop: another submit must still reach local seats.
                drop(_write);
                let outcome =
                    crate::server::harness_listener::federation::send_direct_text_message_with_op(
                        &link, text, None, remote_op,
                    )
                    .await;
                match outcome {
                    Ok(crate::server::harness_listener::federation::DirectSend::Delivered(
                        receipt,
                    )) => {
                        let receipt = Receipt {
                            op,
                            seat,
                            effect: Effect::MessageAccepted {
                                message: receipt.message,
                            },
                        };
                        self.finish_remote_receipt(service, op, &payload, receipt)
                            .await
                    }
                    Ok(crate::server::harness_listener::federation::DirectSend::Refused(
                        refusal,
                    )) => Ok(refuse(map_refusal(&refusal), had_prior)),
                    Ok(crate::server::harness_listener::federation::DirectSend::Unknown(_))
                    | Err(_) => Ok(SubmitOutcome::Unknown { op }),
                }
            }
            Command::Stop {} => {
                if !had_prior {
                    self.store.save_claim(
                        service,
                        op,
                        &Claim {
                            payload,
                            receipt: None,
                        },
                    )?;
                }
                if !had_prior && matches!(status, SeatStatus::Stopped) {
                    let receipt = Receipt {
                        op,
                        seat,
                        effect: Effect::StopAccepted {
                            stopped: Some(true),
                            detail: None,
                        },
                    };
                    self.store.save_claim(
                        service,
                        op,
                        &Claim {
                            payload,
                            receipt: Some(receipt.clone()),
                        },
                    )?;
                    return Ok(SubmitOutcome::Receipt(receipt));
                }
                // Do not hold the mutation gate through the federation stop
                // round trip either.
                drop(_write);
                let event = if let Some(event) =
                    crate::server::harness_listener::federation::spawn::stop_response(
                        0,
                        &coordinator,
                        &remote.address,
                    )
                    .await
                {
                    Some(event)
                } else {
                    crate::server::harness_listener::federation::roster::stop_response(
                        0,
                        &coordinator,
                        &remote.address,
                    )
                };
                let receipt = match event {
                    Some(crate::protocol::ServerEvent::RuntimeCommandResult {
                        data,
                        message,
                        ..
                    }) => Receipt {
                        op,
                        seat,
                        effect: Effect::StopAccepted {
                            stopped: data.get("stopped").and_then(|value| value.as_bool()),
                            detail: (!message.is_empty()).then_some(message),
                        },
                    },
                    Some(crate::protocol::ServerEvent::RosterStopQueued { host, .. }) => Receipt {
                        op,
                        seat,
                        effect: Effect::StopAccepted {
                            stopped: Some(false),
                            detail: Some(format!("Stop pending on {host}: {}", remote.address)),
                        },
                    },
                    Some(crate::protocol::ServerEvent::Done { .. }) => Receipt {
                        op,
                        seat,
                        effect: Effect::StopAccepted {
                            stopped: Some(true),
                            detail: None,
                        },
                    },
                    Some(crate::protocol::ServerEvent::Error { message, .. }) => {
                        crate::logging::warn(&format!("governance remote stop refused: {message}"));
                        return Ok(refuse(Refusal::Unavailable, had_prior));
                    }
                    Some(other) => {
                        crate::logging::warn(&format!(
                            "governance remote stop unexpected event: {other:?}"
                        ));
                        return Ok(SubmitOutcome::Unknown { op });
                    }
                    None => return Ok(refuse(Refusal::NotVisible, had_prior)),
                };
                self.finish_remote_receipt(service, op, &payload, receipt)
                    .await
            }
            Command::Start {} | Command::Restore {} => {
                Err(anyhow!("unauthorized lifecycle command reached submit"))
            }
        }
    }

    async fn finish_remote_receipt(
        &self,
        service: &MissionKey,
        op: OpId,
        payload: &Digest,
        receipt: Receipt,
    ) -> Result<SubmitOutcome> {
        let _write = self.writes.lock().await;
        if let Some(claim) = self.store.claim(service, op)? {
            if claim.payload != *payload {
                return Ok(refused_submit(Some(op), Refusal::OpConflict));
            }
            if let Some(existing) = claim.receipt {
                return Ok(SubmitOutcome::Receipt(existing));
            }
        }
        self.store.save_claim(
            service,
            op,
            &Claim {
                payload: *payload,
                receipt: Some(receipt.clone()),
            },
        )?;
        Ok(SubmitOutcome::Receipt(receipt))
    }
}

fn map_refusal(refusal: &jcode_federation_types::Refusal) -> Refusal {
    match refusal.kind {
        RefusalKind::NotVisible => Refusal::NotVisible,
        RefusalKind::OpConflict => Refusal::OpConflict,
        RefusalKind::Unavailable => Refusal::Unavailable,
        _ => Refusal::Unavailable,
    }
}

pub(super) fn stop_key(service: &jcode_federation_types::governance::MissionKey, op: OpId) -> OpId {
    derived_id("governance-stop", &[&service.to_string(), &op.to_string()])
}
