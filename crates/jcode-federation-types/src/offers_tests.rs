use super::*;
use crate::{Reply, Request, decode_frame, encode_frame};

fn id(byte: u8) -> RouteId {
    RouteId::from_bytes([byte; 16])
}

fn offer(byte: u8, route: &str, api_method: &str, efforts: &[&str]) -> RouteOffer {
    let (_, model) = route.split_once(':').expect("route fixture");
    RouteOffer::new(
        id(byte),
        api_method,
        model,
        efforts.iter().map(|effort| (*effort).to_owned()).collect(),
        None,
    )
    .unwrap()
}

fn table() -> OfferTable {
    let entries = vec![
        ToolManifestEntry::new("read", &serde_json::json!({"type": "object"}), false).unwrap(),
        ToolManifestEntry::new("gmail", &serde_json::json!({"type": "object"}), true).unwrap(),
    ];
    OfferTable::build(
        vec![
            offer(1, "openai:gpt-5.5", "openai-oauth", &["low", "high"]),
            offer(2, "openai-api:gpt-5.5", "openai-api-key", &[]),
            offer(3, "openrouter:claude-x", "openrouter", &["medium"]),
        ],
        entries,
    )
    .unwrap()
}

#[test]
fn dual_auth_spellings_collapse_to_one_canonical_route() {
    for spelling in [
        "openai:gpt-5.5",
        "openai-oauth:gpt-5.5",
        "openai:gpt-5.5@work",
    ] {
        assert_eq!(
            spelling.parse::<RouteSpec>().unwrap().to_string(),
            "openai:gpt-5.5"
        );
    }
    assert_eq!(
        "openai-api:gpt-5.5"
            .parse::<RouteSpec>()
            .unwrap()
            .to_string(),
        "openai-api:gpt-5.5"
    );
    for spelling in ["claude:sonnet", "anthropic:sonnet", "claude-oauth:sonnet"] {
        assert_eq!(
            spelling.parse::<RouteSpec>().unwrap().to_string(),
            "claude:sonnet"
        );
    }
    assert_eq!(
        "anthropic-api-key:sonnet"
            .parse::<RouteSpec>()
            .unwrap()
            .to_string(),
        "claude-api:sonnet"
    );
    let pattern: RoutePattern = "openai:gpt-5.5".parse().unwrap();
    assert!(!pattern.matches(&"openai-api:gpt-5.5".parse().unwrap()));
    assert!(pattern.matches(&"openai-oauth:gpt-5.5".parse().unwrap()));
    let bare: RoutePattern = "gpt-5.5".parse().unwrap();
    assert!(bare.matches(&"openai-api:gpt-5.5".parse().unwrap()));
}

#[test]
fn openai_compatible_profiles_keep_their_provider_key() {
    let profile = provider_for_api_method("openai-compatible:opencode-go").unwrap();
    assert_eq!(profile, "opencode-go");
    assert_eq!(
        provider_for_api_method("openai-compatible:openai-compatible").unwrap(),
        "openai-compatible"
    );
    assert_eq!(canonical_api_method("openai-oauth@work"), "openai-oauth");
    let offer = RouteOffer::new(
        id(7),
        "openai-compatible:opencode-go",
        "glm-5@work",
        vec!["low".into()],
        None,
    )
    .unwrap();
    assert_eq!(offer.route.provider(), "opencode-go");
    assert_eq!(offer.api_method, "openai-compatible:opencode-go");
}

#[test]
fn offer_table_serializes_without_credentials_accounts_or_paths() {
    let json = serde_json::to_string(&table()).unwrap();
    for forbidden in ["token", "secret", "password", "/Users", "/home/", "acct-"] {
        assert!(
            !json.to_ascii_lowercase().contains(forbidden),
            "{forbidden} in {json}"
        );
    }
    let value: serde_json::Value = serde_json::from_str(&json).unwrap();
    fn check_keys(value: &serde_json::Value) {
        match value {
            serde_json::Value::Object(map) => {
                for key in map.keys() {
                    assert!(
                        [
                            "revision",
                            "offers",
                            "tools",
                            "digest",
                            "entries",
                            "route_id",
                            "route",
                            "api_method",
                            "efforts",
                            "effort_cap",
                            "prices",
                            "input_per_mtok_micros",
                            "output_per_mtok_micros",
                            "name",
                            "schema_digest",
                            "needs_local_account",
                        ]
                        .contains(&key.as_str()),
                        "unexpected wire field {key}"
                    );
                }
                for value in map.values() {
                    check_keys(value);
                }
            }
            serde_json::Value::Array(items) => items.iter().for_each(check_keys),
            _ => {}
        }
    }
    check_keys(&value);
    let decoded: OfferTable = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded, table());
}

#[test]
fn a_table_with_a_forged_revision_or_extra_field_is_refused() {
    let json = serde_json::to_value(table()).unwrap();
    let mut forged = json.clone();
    forged["offers"][0]["prices"] = serde_json::json!({"input_per_mtok_micros": 1});
    assert!(serde_json::from_value::<OfferTable>(forged).is_err());

    let mut extra = json.clone();
    extra["offers"][0]["account"] = serde_json::json!("work");
    assert!(serde_json::from_value::<OfferTable>(extra).is_err());

    let mut extra_top = json;
    extra_top["credential"] = serde_json::json!("sk-123");
    assert!(serde_json::from_value::<OfferTable>(extra_top).is_err());
}

#[test]
fn a_placement_cannot_omit_its_revision_or_manifest_digest() {
    let placement = ResolvedPlacement {
        offer_revision: table().revision(),
        manifest_digest: table().tools().digest(),
        route_id: id(1),
        route: "openai:gpt-5.5".parse().unwrap(),
        api_method: "openai-oauth".into(),
        effort: Some("low".into()),
        tools: vec!["read".into()],
        dropped_optional_tools: Vec::new(),
    };
    let mut value = serde_json::to_value(&placement).unwrap();
    assert!(serde_json::from_value::<ResolvedPlacement>(value.clone()).is_ok());
    let object = value.as_object_mut().unwrap();
    object.remove("offer_revision");
    assert!(serde_json::from_value::<ResolvedPlacement>(value).is_err());
    let mut value = serde_json::to_value(&placement).unwrap();
    value.as_object_mut().unwrap().remove("manifest_digest");
    assert!(serde_json::from_value::<ResolvedPlacement>(value).is_err());
}

#[test]
fn a_tool_manifest_digest_binds_its_entries() {
    let entry =
        ToolManifestEntry::new("read", &serde_json::json!({"type": "object"}), false).unwrap();
    let manifest = ToolManifest::from_entries(vec![entry.clone()]).unwrap();
    let mut value = serde_json::to_value(&manifest).unwrap();
    value["digest"] = serde_json::json!(Digest::of(b"other").to_string());
    assert!(serde_json::from_value::<ToolManifest>(value).is_err());
    let changed =
        ToolManifestEntry::new("read", &serde_json::json!({"type": "string"}), false).unwrap();
    assert_ne!(entry.schema_digest, changed.schema_digest);
}

#[test]
fn wire_requests_round_trip() {
    let request = Request::Resolve(Box::new(ResolveRequest {
        placement: ResolvedPlacement {
            offer_revision: table().revision(),
            manifest_digest: table().tools().digest(),
            route_id: id(1),
            route: "openai:gpt-5.5".parse().unwrap(),
            api_method: "openai-oauth".into(),
            effort: Some("low".into()),
            tools: vec!["read".into()],
            dropped_optional_tools: vec!["gmail".into()],
        },
    }));
    let encoded = encode_frame(&request).unwrap();
    let decoded: Request = decode_frame(&encoded[4..]).unwrap();
    assert_eq!(decoded, request);
    let describe = encode_frame(&Request::DescribeOffers).unwrap();
    assert_eq!(
        decode_frame::<Request>(&describe[4..]).unwrap(),
        Request::DescribeOffers
    );
    let reply = Reply::Offers(Box::new(table()));
    let encoded = encode_frame(&reply).unwrap();
    assert_eq!(decode_frame::<Reply>(&encoded[4..]).unwrap(), reply);
    let refused = Reply::Resolve(Box::new(ResolveReply::Refused {
        refusal: PlacementRefusal::new(
            PlacementCause::OfferRevisionStale,
            "stale",
            RouteAvailability::default(),
        ),
    }));
    let encoded = encode_frame(&refused).unwrap();
    assert_eq!(decode_frame::<Reply>(&encoded[4..]).unwrap(), refused);
}
