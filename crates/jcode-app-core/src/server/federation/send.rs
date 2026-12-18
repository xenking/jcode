//! The sending side of a direct message: resolve the address through this
//! daemon's links, then hand the command to the network listener, retrying
//! the same operation until the receiver answers with a receipt or a refusal.

use std::{
    fmt,
    sync::{Mutex, PoisonError},
    time::Duration,
};

use anyhow::{Context, Result, anyhow};
use jcode_federation_types::{
    Command, DirectMessage, OpId, Operation, Receipt, Refusal, RefusalKind, Reply, Request,
};
use tokio::time::Instant;

use super::{Link, Links, RemoteAddress, request::Outbox};

/// Total time a send keeps retrying one operation. Below the swarm tool's
/// 150-second wait for a message request.
const SEND_DEADLINE: Duration = Duration::from_secs(120);
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(20);
const RETRY_PAUSE: Duration = Duration::from_millis(500);

#[derive(Debug)]
struct DeliveryUnknown(OpId);

impl fmt::Display for DeliveryUnknown {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "delivery unknown (operation {}). Do not resend the same content as a new message.",
            self.0
        )
    }
}

impl std::error::Error for DeliveryUnknown {}

#[derive(Debug)]
struct DeliveryRefused(Refusal);

impl fmt::Display for DeliveryRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "delivery refused. Nothing was committed. A new send is safe. {}",
            self.0.detail
        )
    }
}

impl std::error::Error for DeliveryRefused {}

fn failed_send(op: OpId, missing_reply: bool, refusal: Option<Refusal>) -> anyhow::Error {
    match refusal.filter(|_| !missing_reply) {
        Some(refusal) => DeliveryRefused(refusal).into(),
        None => DeliveryUnknown(op).into(),
    }
}

#[derive(Clone)]
struct MessageSender {
    outbox: Outbox,
    #[cfg(feature = "federation-blobs")]
    blobs: std::sync::Arc<super::blobs::BlobStore>,
}

static MESSAGE_SENDER: Mutex<Option<MessageSender>> = Mutex::new(None);

pub(super) fn register(
    outbox: Outbox,
    #[cfg(feature = "federation-blobs")] blobs: std::sync::Arc<super::blobs::BlobStore>,
) {
    *MESSAGE_SENDER
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(MessageSender {
        outbox,
        #[cfg(feature = "federation-blobs")]
        blobs,
    });
}

/// The link `from_session` uses for `to_session`, if `to_session` is a
/// remote address like `fox@ai-core` that this daemon has linked for it.
pub(in crate::server) fn linked_target(from_session: &str, to_session: &str) -> Option<Link> {
    let Ok(address) = to_session.trim().parse::<RemoteAddress>() else {
        return None;
    };
    match Links::path().and_then(|path| Links::load(&path)) {
        Ok(links) => links.outbound(from_session, &address).cloned(),
        Err(error) => {
            crate::logging::warn(&format!("federation links: {error:#}"));
            None
        }
    }
}

/// Result of one direct message sent under a caller-chosen operation ID.
/// `Unknown` means the receiver may have committed it; retry the same ID.
#[derive(Debug)]
pub(in crate::server) enum DirectSend {
    Delivered(Receipt),
    Refused(Refusal),
    Unknown(OpId),
}

pub(in crate::server) async fn send_direct_message(
    link: &Link,
    text: String,
    tldr: Option<String>,
) -> Result<Receipt> {
    let op = OpId::from_bytes(uuid::Uuid::new_v4().into_bytes());
    match send_direct_message_with_op(link, text, tldr, op).await? {
        DirectSend::Delivered(receipt) => Ok(receipt),
        DirectSend::Refused(refusal) => Err(failed_send(op, false, Some(refusal))),
        DirectSend::Unknown(op) => Err(failed_send(op, true, None)),
    }
}

/// Send a direct message under `op`, retrying the same operation ID and
/// payload until a receipt, a refusal, or the send deadline.
pub(in crate::server) async fn send_direct_message_with_op(
    link: &Link,
    text: String,
    tldr: Option<String>,
    op: OpId,
) -> Result<DirectSend> {
    let sender = message_sender()?;
    let message = direct_message(link, text, tldr);
    #[cfg(feature = "federation-blobs")]
    let body = if message.text.contains("[#") {
        let (blobs, peer) = (sender.blobs.clone(), link.daemon);
        tokio::task::spawn_blocking(move || super::blobs::dm::seal(&blobs, peer, message)).await??
    } else {
        Operation::DirectMessage(message)
    };
    #[cfg(not(feature = "federation-blobs"))]
    let body = Operation::DirectMessage(message);
    send_body_with_op(&sender, link, op, body).await
}

/// Send text as text under `op`, without resolving attachment markers. Used
/// by governance, whose local Send path never attaches or seals files.
pub(in crate::server) async fn send_direct_text_message_with_op(
    link: &Link,
    text: String,
    tldr: Option<String>,
    op: OpId,
) -> Result<DirectSend> {
    let sender = message_sender()?;
    let message = direct_message(link, text, tldr);
    send_body_with_op(&sender, link, op, Operation::DirectMessage(message)).await
}

fn message_sender() -> Result<MessageSender> {
    MESSAGE_SENDER
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .context("remote messages need `[iroh] enabled = true` and an iroh build")
}

fn direct_message(link: &Link, text: String, tldr: Option<String>) -> DirectMessage {
    DirectMessage {
        from: link.local.clone(),
        to: link.remote.clone(),
        text,
        tldr,
        attempt: super::spawn::attempt_for_dm(link.local.as_str(), &link.address.to_string()),
    }
}

async fn send_body_with_op(
    sender: &MessageSender,
    link: &Link,
    op: OpId,
    body: Operation,
) -> Result<DirectSend> {
    let attempt_timeout = if matches!(body, Operation::AttachedDirectMessage(_)) {
        SEND_DEADLINE - Duration::from_secs(1)
    } else {
        ATTEMPT_TIMEOUT
    };
    let command = Command {
        op,
        body,
        pull_timeout_ms: None,
    };
    let payload = command.body.digest()?;
    let request = Request::Command(command.clone());
    jcode_federation_types::encode_frame(&request)?;
    let started = Instant::now();
    let mut attempts = 0u32;
    let mut missing_reply = false;
    loop {
        attempts += 1;
        let sent = Instant::now();
        let wait = attempt_timeout.min(SEND_DEADLINE.saturating_sub(started.elapsed()));
        let deadline = sent + wait;
        let outcome = sender
            .outbox
            .request(link.daemon, request.clone(), deadline)
            .await;
        let (error, refusal) = match outcome {
            Ok(Reply::Receipt(receipt))
                if receipt.op == command.op && receipt.payload == payload =>
            {
                crate::logging::event_info(
                    "FEDERATION_SEND",
                    vec![
                        ("phase", "receipt".to_string()),
                        ("to", link.address.to_string()),
                        ("message", receipt.message.to_string()),
                        ("attempts", attempts.to_string()),
                        ("ack_us", sent.elapsed().as_micros().to_string()),
                        ("total_us", started.elapsed().as_micros().to_string()),
                    ],
                );
                return Ok(DirectSend::Delivered(receipt));
            }
            Ok(Reply::Refused(refusal)) if refusal.kind != RefusalKind::Unavailable => {
                return Ok(if missing_reply {
                    DirectSend::Unknown(command.op)
                } else {
                    DirectSend::Refused(refusal)
                });
            }
            Ok(Reply::Refused(refusal)) => (anyhow!(refusal.detail.clone()), Some(refusal)),
            Ok(Reply::OutcomeUnknown { op }) if op == command.op => {
                missing_reply = true;
                (
                    anyhow!("{} could not confirm the inbox write", link.address),
                    None,
                )
            }
            Ok(other) => {
                missing_reply = true;
                (
                    anyhow!("{} sent an unexpected reply: {other:?}", link.address),
                    None,
                )
            }
            Err(error) => {
                missing_reply = true;
                (error, None)
            }
        };
        if started.elapsed() + RETRY_PAUSE >= SEND_DEADLINE {
            return Ok(match refusal.filter(|_| !missing_reply) {
                Some(refusal) => DirectSend::Refused(refusal),
                None => DirectSend::Unknown(command.op),
            });
        }
        crate::logging::event_warn(
            "FEDERATION_SEND",
            vec![
                ("phase", "retry".to_string()),
                ("to", link.address.to_string()),
                ("op", command.op.to_string()),
                ("attempts", attempts.to_string()),
                ("error", format!("{error:#}")),
            ],
        );
        tokio::time::sleep(RETRY_PAUSE).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lost_reply_stays_unknown_even_after_another_attempt_is_refused() {
        let op = OpId::from_bytes([0x25; 16]);
        let refusal = Refusal::new(RefusalKind::AttachmentDeadlineExceeded, "pull timed out");
        let definite = failed_send(op, false, Some(refusal.clone()));
        assert!(definite.is::<DeliveryRefused>());
        let unknown = failed_send(op, true, Some(refusal));
        assert_eq!(unknown.downcast_ref::<DeliveryUnknown>().unwrap().0, op);
        let message = unknown.to_string();
        assert!(message.contains("delivery unknown") && message.contains(&op.to_string()));
        assert!(message.contains("Do not resend"));
    }
}
