use super::*;

#[tokio::test]
async fn a_live_ledger_publishes_each_inner_call_as_it_starts_and_finishes() {
    let mut bus = crate::bus::Bus::global().subscribe();
    let call_id = "live-ledger-parent";
    let ledger = CallLedger::live("live-ledger-session", call_id);
    let input = serde_json::json!({"intent": "Slow step", "command": "sleep 25"});
    ledger.dispatched(1, "bash", &input, "", Instant::now(), true);
    ledger.finished(1, 7, &input, &Ok(ToolOutput::new("ok")));
    ledger.dispatched(2, "bash", &input, "", Instant::now(), true);
    ledger.summary(CodemodeStatus::Success);

    let mut seen = Vec::new();
    while seen.len() < 4 {
        let event = tokio::time::timeout(std::time::Duration::from_secs(5), bus.recv())
            .await
            .expect("receipt snapshot")
            .expect("bus open");
        if let crate::bus::BusEvent::ToolReceipts(receipts) = event
            && receipts.tool_call_id == call_id
        {
            assert_eq!(receipts.session_id, "live-ledger-session");
            seen.push(
                receipts
                    .summary
                    .calls
                    .iter()
                    .map(|call| (call.intent.clone().unwrap(), call.status))
                    .collect::<Vec<_>>(),
            );
        }
    }
    use CodemodeCallStatus::{Interrupted, Running, Success};
    let step = || "Slow step".to_owned();
    assert_eq!(
        seen,
        [
            vec![(step(), Running)],
            vec![(step(), Success)],
            vec![(step(), Success), (step(), Running)],
            vec![(step(), Success), (step(), Interrupted)],
        ]
    );
}
