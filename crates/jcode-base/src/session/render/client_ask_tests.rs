use super::*;

fn record() -> jcode_session_types::AskRecord {
    jcode_session_types::AskRecord::opened_by_client(
        vec![jcode_session_types::AskQuestion {
            question: "Merge batch 1?".into(),
            header: None,
            options: ["Go", "No-go"]
                .map(|label| jcode_session_types::AskOption {
                    label: label.into(),
                    description: None,
                })
                .into(),
            multi_select: false,
            allow_other: false,
            approval: None,
        }],
        serde_json::from_str(r#"{"answers":[{"selected":["Go"]}]}"#).unwrap(),
        jcode_session_types::AskOpener {
            client: "Review hub".into(),
            key: "merge:1".into(),
        },
        "Jcode Desktop on the host machine".into(),
    )
}

#[test]
fn a_client_ask_record_renders_as_a_decision_row_not_a_prompt() {
    let mut session = Session::create_with_id("client-ask-render".into(), None, None);
    session.add_client_ask_record(record());
    let rows = render_messages(&session);
    let decision = rows
        .iter()
        .find(|row| row.ask.as_ref().is_some_and(|ask| ask.opened_by.is_some()))
        .expect("decision row");
    assert_eq!(decision.role, "system");
    assert!(
        decision
            .content
            .starts_with("[Decision asked by Review hub")
    );
    assert!(rows.iter().all(|row| row.role != "user"), "{rows:?}");
    // The model reads the same labelled text.
    let provider = session.messages_for_provider_uncached();
    assert!(provider.iter().any(|message| matches!(
        message.content.first(),
        Some(ContentBlock::Text { text, .. }) if text.contains("Q: Merge batch 1? -> Go")
    )));
}
