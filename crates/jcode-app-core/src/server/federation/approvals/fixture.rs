//! Local-only debug fixture for rehearsing remote approvals and a prepared
//! effect that W runs once on redemption.

use super::*;

type RequestRow = (
    String,
    Option<String>,
    i64,
    Option<String>,
    Option<String>,
    Option<String>,
    i64,
    Option<i64>,
);

#[cfg(debug_assertions)]
pub(super) fn withdraw_persisted(home: &Path, approval: ApprovalId, reason: &str) -> Result<bool> {
    let store = Store::new(home);
    if !store.exists()? {
        return Ok(false);
    }
    finish_card_commit(
        &store,
        approval,
        ApprovalDecision::Withdrawn {
            reason: reason.to_owned(),
        },
    )
}

pub(super) fn run_effect(effect: &str) -> Result<()> {
    use std::io::Write;
    let value: Value = serde_json::from_str(effect)?;
    let mut touched = false;
    if let Some(path) = value.get("touch").and_then(Value::as_str) {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?
            .write_all(b"")?;
        touched = true;
    }
    if let Some(append) = value.get("append") {
        let path = append
            .get("path")
            .and_then(Value::as_str)
            .context("append effect needs a path")?;
        let text = append
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("run\n");
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?
            .write_all(text.as_bytes())?;
        touched = true;
    }
    ensure!(touched, "effect names no action");
    Ok(())
}

/// Local debug fixture: raise, inspect and withdraw remote approvals from an
/// isolated build. A raised card may carry a prepared effect W runs once on
/// redemption, which is how F4d-owned continuations are rehearsed here.
#[cfg(debug_assertions)]
pub fn approval_test(input: &str) -> Result<Value> {
    ensure!(
        jcode_env::var("JCODE_TEST_SESSION").as_deref() == Ok("1")
            && crate::storage::running_with_sandboxed_home(),
        "approval-test requires JCODE_TEST_SESSION=1 and an isolated JCODE_HOME"
    );
    let home = crate::storage::jcode_dir()?;
    let fixture: Value = serde_json::from_str(input)?;
    let action = fixture
        .get("action")
        .and_then(Value::as_str)
        .context("approval-test needs an action")?;
    match action {
        "raise" => {
            let session = fixture
                .get("session")
                .and_then(Value::as_str)
                .context("raise needs a bound session")?;
            let (seat, peer) = budget::session_binding(&home, session)?
                .context("session is not bound to a remote coordinator")?;
            if let Some(expected) = fixture.get("seat").and_then(Value::as_str)
                && expected != seat.0.to_string()
            {
                anyhow::bail!("session is bound to a different seat");
            }
            let route = RemoteRoute {
                peer,
                seat,
                attempt: DEFAULT_ATTEMPT,
            };
            let class: jcode_federation_types::approval::ApprovalClass =
                match fixture.get("class").and_then(Value::as_str) {
                    Some(name) => serde_json::from_value(Value::String(name.to_owned()))?,
                    None => jcode_federation_types::approval::ApprovalClass::Question,
                };
            let text = fixture
                .get("question")
                .and_then(Value::as_str)
                .context("raise needs a question")?
                .to_owned();
            let options: Vec<String> = fixture
                .get("options")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .filter(|items: &Vec<String>| !items.is_empty())
                .unwrap_or_else(|| vec!["Approve".into(), "Deny".into()]);
            let questions = vec![crate::protocol::AskQuestion {
                question: text,
                header: fixture
                    .get("header")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                options: options
                    .iter()
                    .map(|label| crate::protocol::AskOption {
                        label: label.clone(),
                        description: None,
                    })
                    .collect(),
                multi_select: false,
                allow_other: false,
                approval: None,
            }];
            let approval = ApprovalId(store::fresh_id());
            let timeout_ms = fixture.get("timeout_ms").and_then(Value::as_u64);
            let effect = fixture.get("effect").cloned();
            let (approval, digest) = raise_persisted(
                &home,
                CardDraft {
                    route,
                    approval,
                    class,
                    questions: &questions,
                    body: None,
                    timeout_ms,
                    effect,
                },
            )?;
            card::timing("asked", approval, &[("seat", route.seat.0.to_string())]);
            Ok(json!({
                "approval": approval.to_string(),
                "seat": route.seat.0.to_string(),
                "digest": digest.to_string(),
                "peer": route.peer.to_string(),
            }))
        }
        "status" => {
            let approval = ApprovalId(
                fixture
                    .get("approval")
                    .and_then(Value::as_str)
                    .context("status needs an approval")?
                    .parse()?,
            );
            let store = Store::new(&home);
            if !store.exists()? {
                return Ok(json!({"found": false}));
            }
            let db = store.connect()?;
            let request: Option<RequestRow> = db
                .query_row(
                    "SELECT state,decision,redeemed,effect,report,decision_op,effect_done,attempt FROM requests WHERE approval=?1",
                    [approval.0.to_string()],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                            row.get(6)?,
                            row.get(7)?,
                        ))
                    },
                )
                .optional()?;
            if let Some((
                state,
                decision,
                redeemed,
                effect,
                report,
                decision_op,
                effect_done,
                attempt,
            )) = request
            {
                let op: Option<(Option<String>,)> = db
                    .query_row(
                        "SELECT rejection FROM outbox WHERE job=?1",
                        [format!("request:{}", approval.0)],
                        |row| Ok((row.get(0)?,)),
                    )
                    .optional()?;
                return Ok(json!({
                    "found": true,
                    "state": state,
                    "decision": decision,
                    "redeemed": redeemed != 0,
                    "effect": effect,
                    "effect_done": effect_done != 0,
                    "report": report,
                    "decision_op": decision_op,
                    "attempt": attempt,
                    "request_rejection": op.and_then(|(rejection,)| rejection),
                }));
            }
            let pending: Option<(String, Option<i64>, Option<String>)> = db
                .query_row(
                    "SELECT status,deadline_ms,status_note FROM pending WHERE approval=?1",
                    [approval.0.to_string()],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            Ok(match pending {
                Some((status, deadline_ms, status_note)) => json!({
                    "found": true,
                    "pending": status,
                    "deadline_ms": deadline_ms,
                    "status_note": status_note,
                    "decision_rejection": db
                        .query_row(
                            "SELECT rejection FROM outbox WHERE job=?1",
                            [format!("decision:{}", approval.0)],
                            |row| row.get::<_, Option<String>>(0),
                        )
                        .optional()?
                        .flatten(),
                }),
                None => json!({"found": false}),
            })
        }
        "withdraw" => {
            let approval = ApprovalId(
                fixture
                    .get("approval")
                    .and_then(Value::as_str)
                    .context("withdraw needs an approval")?
                    .parse()?,
            );
            let reason = fixture
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("withdrawn by the coordinator");
            let withdrawn = withdraw_persisted(&home, approval, reason)?;
            Ok(json!({"withdrawn": withdrawn}))
        }
        other => anyhow::bail!("unknown approval-test action {other:?}"),
    }
}
