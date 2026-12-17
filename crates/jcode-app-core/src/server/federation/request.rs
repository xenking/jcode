use anyhow::{Context, Result, anyhow};
use jcode_federation_types::{DaemonId, Reply, Request};
use tokio::{
    sync::{mpsc, oneshot},
    time::Instant,
};

/// One request for the listener to carry to a peer daemon.
pub struct Outgoing {
    pub peer: DaemonId,
    pub request: Request,
    pub reply_deadline: Instant,
    pub reply: oneshot::Sender<Result<Reply>>,
}

#[derive(Clone)]
pub(super) struct Outbox(mpsc::UnboundedSender<Outgoing>);

impl Outbox {
    pub(super) fn channel() -> (Self, mpsc::UnboundedReceiver<Outgoing>) {
        let (sender, receiver) = mpsc::unbounded_channel();
        (Self(sender), receiver)
    }

    pub(super) async fn request(
        &self,
        peer: DaemonId,
        request: Request,
        reply_deadline: Instant,
    ) -> Result<Reply> {
        let (reply, answer) = oneshot::channel();
        self.0
            .send(Outgoing {
                peer,
                request,
                reply_deadline,
                reply,
            })
            .map_err(|_| anyhow!("the iroh listener has stopped"))?;
        tokio::time::timeout_at(reply_deadline, answer)
            .await
            .context("the federation reply deadline elapsed")?
            .context("the iroh listener dropped the request")?
    }
}
