#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CommitState {
    Pending,
    Cancelled,
    Committed,
}

#[derive(Clone, Debug)]
pub(crate) struct RolloutCancellation(tokio::sync::watch::Sender<CommitState>);

impl RolloutCancellation {
    pub(crate) fn new(cancellable: bool) -> Self {
        Self(
            tokio::sync::watch::channel(if cancellable {
                CommitState::Pending
            } else {
                CommitState::Committed
            })
            .0,
        )
    }

    pub(crate) async fn cancelled(&self) {
        let mut state = self.0.subscribe();
        if state
            .wait_for(|state| *state == CommitState::Cancelled)
            .await
            .is_err()
        {
            // A closed channel is not a cancellation. The sender is kept alive
            // by self, but never act on a missing sender as if it said Cancel.
            std::future::pending::<()>().await;
        }
    }

    pub(crate) fn cancel(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.0.send_if_modified(|state| {
                if *state == CommitState::Committed {
                    return false;
                }
                *state = CommitState::Cancelled;
                true
            }),
            "rollout has already committed and cannot be cancelled"
        );
        Ok(())
    }

    pub(crate) fn commit(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.0.send_if_modified(|state| {
                if *state != CommitState::Pending {
                    return false;
                }
                *state = CommitState::Committed;
                true
            }),
            "rollout cancelled before commit"
        );
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub(crate) struct RolloutReload {
    pub id: String,
    pub deadline: tokio::time::Instant,
    pub force: bool,
    pub cancellation: Option<RolloutCancellation>,
}

impl RolloutReload {
    pub(crate) async fn until<T>(
        &self,
        deadline: tokio::time::Instant,
        work: impl std::future::Future<Output = anyhow::Result<T>>,
    ) -> anyhow::Result<T> {
        tokio::select! {
            biased;
            () = async {
                match &self.cancellation {
                    Some(cancel) => cancel.cancelled().await,
                    None => std::future::pending().await,
                }
            } => anyhow::bail!("rollout cancelled"),
            () = tokio::time::sleep_until(deadline) => anyhow::bail!("rollout admission deadline elapsed"),
            result = work => result,
        }
    }
}
