use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use jcode_federation_types::{Refusal, RefusalKind, Reply, blob::MAX_PULL_TIME};
use tokio::time::Instant;

pub struct AttachmentAttempt {
    deadline: Instant,
    cancelled: Arc<AtomicBool>,
}

/// Kept on the response stream while the handler can start an inbox write.
pub struct AttachmentResponse(Arc<AtomicBool>);

impl Drop for AttachmentResponse {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

impl AttachmentAttempt {
    pub fn open(budget: Duration) -> (Self, AttachmentResponse) {
        let cancelled = Arc::new(AtomicBool::new(false));
        let deadline = Instant::now() + budget.min(MAX_PULL_TIME);
        (
            Self {
                deadline,
                cancelled: cancelled.clone(),
            },
            AttachmentResponse(cancelled),
        )
    }

    pub(super) fn deadline(&self) -> Instant {
        self.deadline
    }

    pub(super) fn commit_refusal(&self) -> Option<Reply> {
        (self.cancelled.load(Ordering::Acquire) || Instant::now() >= self.deadline).then(expired)
    }
}

pub(super) fn expired() -> Reply {
    Reply::Refused(Refusal::new(
        RefusalKind::AttachmentDeadlineExceeded,
        "required attachments did not finish before the receiver's delivery deadline",
    ))
}
