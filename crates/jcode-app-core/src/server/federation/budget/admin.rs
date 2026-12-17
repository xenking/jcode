//! Local-only fixture for pre-linked sessions. Not an execution permit.

use std::time::Duration;

use anyhow::{Result, ensure};
use jcode_federation_types::{
    DaemonId, OpId, SessionKey,
    budget::{BudgetOperation, CreditId, Envelope, SeatId},
};
use rusqlite::params;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    journal, outbox,
    store::{self, Store},
};
use crate::server::harness_listener::federation::Links;

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum Fixture {
    AddSeat {
        seat: SeatId,
        parent: Option<SeatId>,
        executor: DaemonId,
        envelope: Envelope,
    },
    Cap {
        seat: SeatId,
        cap: Envelope,
    },
    Bind {
        seat: SeatId,
        local: SessionKey,
        root: DaemonId,
        remote: SessionKey,
    },
    Grant {
        seat: SeatId,
        parent: SeatId,
        amount: Envelope,
        request: Option<OpId>,
    },
    Seal {
        credit: CreditId,
    },
    Status {
        seat: SeatId,
    },
}

fn enabled() -> bool {
    jcode_env::var("JCODE_TEST_SESSION").as_deref() == Ok("1")
        && crate::storage::running_with_sandboxed_home()
}

pub fn budget_test(input: &str) -> Result<Value> {
    ensure!(
        enabled(),
        "budget-test requires JCODE_TEST_SESSION=1 and an isolated JCODE_HOME"
    );
    let store = Store::new(&crate::storage::jcode_dir()?);
    let fixture = serde_json::from_str(input)?;
    if !store.exists()? {
        store.initialize()?;
    }
    store.commit(|db| {
        if let Fixture::Bind { seat, local, root, remote } = fixture {
            let links = Links::load(&Links::path()?)?;
            ensure!(links.inbound(root, &remote, &local).is_some(), "pair the sessions with iroh link first");
            db.execute("INSERT INTO bindings(seat,session,root) VALUES(?1,?2,?3)",
                params![seat.0.to_string(), local.as_str(), root.to_string()])?;
            return Ok(json!({"bound": seat}));
        }
        if let Fixture::Seal { credit } = fixture {
            journal::seal(db, credit)?;
            return Ok(json!({"sealed": credit}));
        }
        let mut tree = store::tree(db)?;
        let reply = match fixture {
            Fixture::AddSeat { seat, parent, executor, envelope } => {
                tree.add_seat(seat, parent, executor, envelope)?;
                json!({"added": seat})
            }
            Fixture::Cap { seat, cap } => {
                tree.set_cap(seat, cap)?;
                json!({"cap": cap})
            }
            Fixture::Grant { seat, parent, amount, request } => {
                let op = outbox::fresh_id();
                let credit = tree.reserve(CreditId(op), seat, parent, amount, request)?;
                outbox::enqueue(db, &format!("grant:{op}"), tree.executor(seat)?, op,
                    BudgetOperation::Credit { credit, request })?;
                json!({"credit": credit})
            }
            Fixture::Status { seat } => {
                let pending = tree.pending(seat)?.map(|(parent, id, amount)| json!({"parent": parent, "request": id, "amount": amount}));
                return Ok(json!({"balance": tree.balance(seat)?, "pending": pending}));
            }
            Fixture::Bind { .. } | Fixture::Seal { .. } => unreachable!(),
        };
        store::save_tree(db, &tree)?;
        Ok(reply)
    })
}

pub(super) async fn after_debit() -> Result<()> {
    if !enabled() {
        return Ok(());
    }
    let pause = crate::storage::jcode_dir()?
        .join("federation")
        .join("budget-test-pause");
    if pause.try_exists()? {
        crate::logging::event_info(
            "FEDERATION_BUDGET_TEST_DEBIT_COMMITTED",
            [("phase", "before_effect")],
        );
        while pause.try_exists()? {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    Ok(())
}
