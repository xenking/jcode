use std::sync::Arc;

use anyhow::{Result, anyhow};
use jcode_federation_types::{
    DaemonId, MessageId, OpId, RefusalKind, Reply as InboxReply,
    governance::{
        Command, Effect, Receipt, Refusal, SeatSelector, SubmitOutcome, derived_id, payload_digest,
    },
};

use super::super::inbox::Delivery;
use super::{Governance, Principal, projection::seat_id, refused_submit, store::Claim};
use crate::server::{live_turn::wake_input, update_member_status};

const MAX_MESSAGE: usize = 64 * 1024;

impl Governance {
    pub(super) async fn submit(
        &self,
        principal: &Principal,
        native: Option<&str>,
        op: OpId,
        seat: SeatSelector,
        command: Command,
    ) -> Result<SubmitOutcome> {
        let refused = |reason| refused_submit(Some(op), reason);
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
                    effect: Effect::StopAccepted,
                }));
            }
        }

        let members = Arc::clone(&self.swarm.members).read_owned().await;
        let Some(member) = members.values().find(|member| {
            native.is_some()
                && member.swarm_id.as_deref() == native
                && seat_id(seat.swarm, &member.session_id) == seat.seat
        }) else {
            return Ok(if prior.is_some() {
                SubmitOutcome::Unknown { op }
            } else {
                refused(Refusal::NotVisible)
            });
        };
        let session = member.session_id.clone();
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
                Effect::StopAccepted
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
}

pub(super) fn stop_key(service: &jcode_federation_types::governance::MissionKey, op: OpId) -> OpId {
    derived_id("governance-stop", &[&service.to_string(), &op.to_string()])
}
