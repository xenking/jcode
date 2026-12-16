//! The sending side of a direct message: resolve the address through this
//! daemon's links, then hand the command to the network listener, retrying
//! the same operation until the receiver answers with a receipt or a refusal.

use std::{
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use jcode_federation_types::{
    Command, DaemonId, DirectMessage, OpId, Operation, Receipt, RefusalKind, Reply, Request,
};
use tokio::sync::{mpsc, oneshot};

use super::{Link, Links, RemoteAddress};

/// One request for the listener to carry to a peer daemon. The listener
/// answers on `reply` with the peer's reply or a transport error.
pub struct Outgoing {
    pub peer: DaemonId,
    pub request: Request,
    pub reply: oneshot::Sender<Result<Reply>>,
}

/// Total time a send keeps retrying one operation. Below the swarm tool's
/// 150-second wait for a message request.
const SEND_DEADLINE: Duration = Duration::from_secs(120);
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(20);
const RETRY_PAUSE: Duration = Duration::from_millis(500);

#[derive(Clone)]
struct Outbox {
    sender: mpsc::UnboundedSender<Outgoing>,
    #[cfg(feature = "federation-blobs")]
    blobs: std::sync::Arc<super::blobs::BlobStore>,
}

static OUTBOX: Mutex<Option<Outbox>> = Mutex::new(None);

pub(super) fn open_outbox(
    #[cfg(feature = "federation-blobs")] blobs: std::sync::Arc<super::blobs::BlobStore>,
) -> mpsc::UnboundedReceiver<Outgoing> {
    let (sender, receiver) = mpsc::unbounded_channel();
    *OUTBOX.lock().unwrap_or_else(PoisonError::into_inner) = Some(Outbox {
        sender,
        #[cfg(feature = "federation-blobs")]
        blobs,
    });
    receiver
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

pub(in crate::server) async fn send_direct_message(
    link: &Link,
    text: String,
    tldr: Option<String>,
) -> Result<Receipt> {
    let outbox = OUTBOX
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .context("remote messages need `[iroh] enabled = true` and an iroh build")?;
    let message = DirectMessage {
        from: link.local.clone(),
        to: link.remote.clone(),
        text,
        tldr,
    };
    #[cfg(feature = "federation-blobs")]
    let body = if message.text.contains("[#") {
        let (blobs, peer) = (outbox.blobs.clone(), link.daemon);
        tokio::task::spawn_blocking(move || super::blobs::dm::seal(&blobs, peer, message)).await??
    } else {
        Operation::DirectMessage(message)
    };
    #[cfg(not(feature = "federation-blobs"))]
    let body = Operation::DirectMessage(message);
    let attempt_timeout = if matches!(body, Operation::AttachedDirectMessage(_)) {
        SEND_DEADLINE - Duration::from_secs(1)
    } else {
        ATTEMPT_TIMEOUT
    };
    let command = Command {
        op: OpId::from_bytes(uuid::Uuid::new_v4().into_bytes()),
        body,
    };
    let payload = command.body.digest()?;
    let request = Request::Command(command.clone());
    jcode_federation_types::encode_frame(&request)?;
    let started = Instant::now();
    let mut attempts = 0u32;
    loop {
        attempts += 1;
        let sent = Instant::now();
        let wait = attempt_timeout.min(SEND_DEADLINE.saturating_sub(started.elapsed()));
        let outcome = tokio::time::timeout(wait, outbox.request(link.daemon, request.clone()))
            .await
            .unwrap_or_else(|_| Err(anyhow!("no reply within {wait:?}")));
        let error = match outcome {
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
                return Ok(receipt);
            }
            Ok(Reply::Refused(refusal)) if refusal.kind != RefusalKind::Unavailable => {
                bail!("{} refused the message: {}", link.address, refusal.detail)
            }
            Ok(Reply::Refused(refusal)) => anyhow!(refusal.detail),
            Ok(other) => bail!("{} sent an unexpected reply: {other:?}", link.address),
            Err(error) => error,
        };
        if started.elapsed() + RETRY_PAUSE >= SEND_DEADLINE {
            return Err(error.context(format!(
                "could not reach {} after {attempts} attempts",
                link.address
            )));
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

impl Outbox {
    async fn request(&self, peer: DaemonId, request: Request) -> Result<Reply> {
        let (reply, answer) = oneshot::channel();
        self.sender
            .send(Outgoing {
                peer,
                request,
                reply,
            })
            .map_err(|_| anyhow!("the iroh listener has stopped"))?;
        answer
            .await
            .context("the iroh listener dropped the request")?
    }
}
