//! Acknowledge a parent credit reduction before funding a nested child.

use std::path::Path;

use anyhow::{Result, anyhow, bail};
use jcode_federation_types::{
    Command, DaemonId, OpId, Operation, Reply, Request, SeatId,
    budget::{BudgetOperation, Credit, Envelope},
};

use super::super::budget;
use super::remote::Transport;
use super::store::fresh_op;

static CHILD_TRANSFERS: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

pub(super) async fn reserve(
    home: &Path,
    transport: &dyn Transport,
    parent: SeatId,
    parent_credit: jcode_federation_types::budget::CreditId,
    child: SeatId,
    executor: DaemonId,
    amount: Envelope,
) -> Result<Credit> {
    let _serial = CHILD_TRANSFERS.lock().await;
    let (remaining, parent_executor) =
        budget::child_move_plan(home, parent, parent_credit, amount)?;
    let op = fresh_op();
    let request = Request::Command(Command {
        op,
        body: Operation::Budget(BudgetOperation::ReduceCredit {
            credit: parent_credit,
            amount: remaining,
        }),
        pull_timeout_ms: None,
    });
    match transport.request(parent_executor, request).await? {
        Reply::BudgetReceipt(receipt) if receipt.receipt.op == op => {}
        Reply::Refused(refusal) => bail!("parent credit reduction refused: {}", refusal.detail),
        other => bail!("parent credit reduction was not acknowledged: {other:?}"),
    }
    budget::apply_child_move(home, parent, parent_credit, child, executor, amount)
        .map_err(|error| anyhow!("{error:#}"))
}
