use super::super::{ReceiptReporter, ToolOutput, foreground_receipts, mcp_approval, remote_exec};
use anyhow::Result;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::Instant;

pub(super) const SETTLEMENT_MARGIN: Duration = Duration::from_secs(15);
pub(in crate::tool) const BASH_NOT_RUN: &str = "Bash command was not started: its foreground timeout and receipt do not fit the remaining codemode budget. Run the command separately or use run_in_background: true and check it with bg.";

tokio::task_local! {
    pub(super) static WAIT_DEADLINE: Instant;
    pub(super) static SCRIPT_CALL: (Arc<Dispatch>, usize);
}

fn deadline() -> Option<Instant> {
    let Ok(deadline) = WAIT_DEADLINE.try_with(|deadline| *deadline) else {
        return None;
    };
    match mcp_approval::HUMAN_WAIT.try_with(|clock| clock.paused()) {
        Ok(paused) => Some(deadline + paused),
        Err(_) => Some(deadline),
    }
}

pub(in crate::tool) fn cap_wait_seconds(seconds: u64) -> u64 {
    deadline().map_or(seconds, |deadline| {
        seconds.min(deadline.saturating_duration_since(Instant::now()).as_secs())
    })
}

pub(in crate::tool) fn bash_start_deadline(required: Duration) -> Result<Option<Instant>> {
    deadline()
        .map(|deadline| {
            deadline
                .checked_sub(required)
                .filter(|latest| *latest > Instant::now())
                .ok_or_else(|| anyhow::anyhow!(BASH_NOT_RUN))
        })
        .transpose()
}

pub(in crate::tool) fn record_bash_handoff(id: &str) {
    let recorded = SCRIPT_CALL.try_with(|(dispatch, seq)| {
        dispatch
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .handoffs
            .insert(*seq, id.to_owned());
    });
    if recorded.is_err() {
        crate::logging::debug("Bash handoff has no active codemode subcall");
    }
}

pub(super) fn lost_receipt() -> remote_exec::UnknownToolOutcome {
    remote_exec::UnknownToolOutcome::new(
        "A codemode subcall lost its receipt. Earlier subcalls may have completed. Do not rerun the script.",
    )
}

#[derive(Default)]
struct State {
    closed: bool,
    lost: bool,
    in_flight: usize,
    handoffs: BTreeMap<usize, String>,
}

pub(super) struct Dispatch {
    state: Mutex<State>,
    on_loss: Option<ReceiptReporter>,
}

impl Dispatch {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::default(),
            on_loss: foreground_receipts::current(),
        })
    }

    pub(super) fn begin(&self) -> Result<Pending<'_>, &'static str> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed || state.lost {
            return Err("Script stopped after losing a tool receipt");
        }
        if !state.handoffs.is_empty() {
            return Err("Script stopped while a Bash result is pending");
        }
        state.in_flight += 1;
        Ok(Pending {
            dispatch: self,
            received: false,
        })
    }

    pub(super) fn handoff(&self, seq: usize) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .handoffs
            .contains_key(&seq)
    }

    pub(super) fn reporter(self: &Arc<Self>) -> ReceiptReporter {
        let dispatch = self.clone();
        Arc::new(move |error| dispatch.lose(error))
    }

    fn lose(&self, error: &anyhow::Error) {
        let first = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            !std::mem::replace(&mut state.lost, true)
        };
        if first && let Some(report) = &self.on_loss {
            report(error);
        }
    }

    pub(super) fn close(&self) -> (bool, Option<ToolOutput>) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.closed = true;
        let lost = state.lost || state.in_flight != 0;
        let handoffs = std::mem::take(&mut state.handoffs);
        drop(state);
        (
            lost,
            (!handoffs.is_empty()).then(|| handoff_report(handoffs)),
        )
    }
}

pub(super) struct Pending<'a> {
    dispatch: &'a Dispatch,
    received: bool,
}

impl Pending<'_> {
    pub(super) fn received(mut self) {
        self.received = true;
    }
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        if !self.received {
            self.dispatch.lose(&lost_receipt().into());
        }
        self.dispatch
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .in_flight -= 1;
    }
}

fn handoff_report(tasks: BTreeMap<usize, String>) -> ToolOutput {
    const SHOWN: usize = 32;
    let mut text = String::from(
        "Bash is continuing in the background. The script stopped issuing tools. Other subcalls may have run, so do not rerun the script or commands. Use bg action=wait with the original task IDs.\n",
    );
    if tasks.len() > SHOWN {
        text.push_str(&format!(
            "Showing {SHOWN} of {} tasks. Use bg action=list for the rest.\n",
            tasks.len()
        ));
    }
    for (seq, id) in tasks.into_iter().take(SHOWN) {
        text.push_str(&format!("Subcall {seq} · Task ID: {id}\n"));
    }
    ToolOutput::new(text).with_title("codemode: Bash pending")
}
