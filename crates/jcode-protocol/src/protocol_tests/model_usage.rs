#[test]
fn model_usage_delta_requires_explicit_catalog_opt_in() {
    let old = serde_json::json!({"type":"get_model_catalog","id":7});
    let request: Request = serde_json::from_value(old.clone()).unwrap();
    assert!(matches!(
        request,
        Request::GetModelCatalog {
            subscribe_usage_updates: false,
            ..
        }
    ));
    assert_eq!(serde_json::to_value(request).unwrap(), old);
    let new = serde_json::json!({"type":"get_model_catalog","id":8,"subscribe_usage_updates":true});
    let request: Request = serde_json::from_value(new.clone()).unwrap();
    assert!(matches!(
        request,
        Request::GetModelCatalog {
            subscribe_usage_updates: true,
            ..
        }
    ));
    assert_eq!(serde_json::to_value(request).unwrap(), new);
}

#[test]
fn model_usage_route_metadata_defaults_absent_and_round_trips() {
    let old = serde_json::json!({"model":"m","provider":"OpenAI","api_method":"openai-oauth",
        "available":true,"detail":"ready"});
    let route: jcode_provider_core::ModelRoute = serde_json::from_value(old.clone()).unwrap();
    assert_eq!(route.usage, None);
    assert_eq!(serde_json::to_value(route).unwrap(), old);
    let event = serde_json::json!({"type":"model_usage_updated","route":{
        "model":"m","provider":"OpenAI","api_method":"openai-oauth","available":true,"detail":"ready",
        "usage":{"count":3,"last_used_unix_secs":100,"tracking_started_unix_secs":10,
            "selection_count":5,"last_selected_unix_secs":8}}});
    let parsed: ServerEvent = serde_json::from_value(event.clone()).unwrap();
    assert_eq!(serde_json::to_value(parsed).unwrap(), event);
}

#[test]
fn route_account_and_icon_default_absent_and_round_trip() {
    let old = serde_json::json!({"model":"m","provider":"Anthropic","api_method":"claude-oauth@fox",
        "available":true,"detail":"ready"});
    let route: jcode_provider_core::ModelRoute = serde_json::from_value(old.clone()).unwrap();
    assert_eq!(
        (route.account.as_deref(), route.icon.as_deref()),
        (None, None)
    );
    assert_eq!(serde_json::to_value(route).unwrap(), old);
    let new = serde_json::json!({"model":"m","provider":"Anthropic","api_method":"claude-oauth@fox",
        "available":true,"detail":"ready","account":"claude:fox","icon":"🦊"});
    let route: jcode_provider_core::ModelRoute = serde_json::from_value(new.clone()).unwrap();
    assert_eq!(route.account.as_deref(), Some("claude:fox"));
    assert_eq!(serde_json::to_value(route).unwrap(), new);
}

#[test]
fn masked_provider_email_is_additive_and_null_clears_identity() -> Result<()> {
    for packet in [
        r#"{"type":"history","id":1,"session_id":"s","messages":[]}"#,
        r#"{"type":"model_changed","id":1,"model":"m"}"#,
    ] {
        let mut wire: serde_json::Value = serde_json::from_str(packet)?;
        let old: ServerEvent = serde_json::from_value(wire.clone())?;
        assert!(serde_json::to_value(old)?["provider_oauth_masked_email"].is_null());
        wire["provider_oauth_masked_email"] = serde_json::json!("j***1@example.com");
        let event: ServerEvent = serde_json::from_value(wire)?;
        assert_eq!(
            serde_json::to_value(event)?["provider_oauth_masked_email"],
            "j***1@example.com"
        );
    }
    Ok(())
}

#[test]
fn provider_oauth_account_label_defaults_and_roundtrips() -> Result<()> {
    for legacy in [
        r#"{"type":"history","id":1,"session_id":"test","messages":[]}"#,
        r#"{"type":"model_changed","id":1,"model":"test"}"#,
    ] {
        for label in [None, Some("work"), Some("personal-α")] {
            let mut value: serde_json::Value = serde_json::from_str(legacy)?;
            if let Some(label) = label {
                value["provider_oauth_account_label"] = label.into();
            }
            let event = parse_event_json(&value.to_string())?;
            let actual = match &event {
                ServerEvent::History {
                    provider_oauth_account_label,
                    ..
                }
                | ServerEvent::ModelChanged {
                    provider_oauth_account_label,
                    ..
                } => provider_oauth_account_label.as_deref(),
                _ => return Err(anyhow!("wrong event type")),
            };
            assert_eq!(actual, label);
            let wire = encode_event(&event);
            let encoded: serde_json::Value = serde_json::from_str(wire.trim())?;
            assert_eq!(
                encoded["provider_oauth_account_label"],
                serde_json::json!(label)
            );
            let decoded = parse_event_json(wire.trim())?;
            match decoded {
                ServerEvent::History {
                    provider_oauth_account_label,
                    ..
                }
                | ServerEvent::ModelChanged {
                    provider_oauth_account_label,
                    ..
                } => {
                    assert_eq!(provider_oauth_account_label.as_deref(), label);
                }
                _ => return Err(anyhow!("wrong event type")),
            }
        }
    }
    Ok(())
}
