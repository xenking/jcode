use super::*;

const EXAMPLES: &[u8] =
    include_bytes!("../../../../../tests/fixtures/context_selection_v1/examples.json");
const EXPECTED: &str = "d6892efe7b3b3ce6c409195238de2ff8702f6eea8aab864621113319e5140f2b";

fn vectors() -> Vec<serde_json::Value> {
    let data: serde_json::Value = serde_json::from_slice(EXAMPLES).unwrap();
    assert_eq!(data["version"], 1);
    assert_eq!(format!("{:x}", Sha256::digest(EXAMPLES)), EXPECTED);
    data["vectors"].as_array().unwrap().clone()
}

fn sample() -> Decision {
    serde_json::from_value(vectors()[0]["decision"].clone()).unwrap()
}

#[test]
fn shared_examples_match_the_server_dto_without_inventing_unknown_rows() {
    let cases = vectors();
    assert_eq!(cases.len(), 11);
    for case in cases {
        let d: Decision = serde_json::from_value(case["decision"].clone()).unwrap();
        assert_eq!(serde_json::to_value(&d).unwrap(), case["decision"]);
        assert_eq!(
            d.exact_map().is_some(),
            case["expected_exact_map"],
            "{}",
            case["name"]
        );
        if let Some(stock) = d.volumes.stock {
            assert_eq!(
                d.volumes.saved_vs_stock,
                Some(stock as i64 - d.volumes.shown as i64)
            );
        }
    }
}

#[test]
fn malformed_and_out_of_scope_maps_are_never_exact() {
    let check = |change: fn(&mut Decision)| {
        let mut d = sample();
        change(&mut d);
        assert!(d.exact_map().is_none());
    };
    check(|d| d.identity.session.clear());
    check(|d| d.identity.projection_version = 0);
    check(|d| d.ranges[0].original_lines = [0, 1]);
    check(|d| d.ranges[2].original_lines = [5, 33]);
    check(|d| d.ranges[0].shown_lines = Some([1, 3]));
    check(|d| d.ranges[1].source_bytes = Some([1, 4]));
    check(|d| d.ranges[4].rank = Some(0));
    check(|d| d.ranges[4].source_bytes = Some([1100, 9999]));
    check(|d| d.omitted = Some(90));
    check(|d| d.state = SelectionState::Fallback);
}

#[test]
fn detail_cap_never_claims_full_coverage() {
    let mut d = sample();
    d.ranges = d.ranges.iter().cycle().take(300).cloned().collect();
    let blob = d.bounded().unwrap();
    assert!(blob.len() <= TRACE_BYTES);
    let read: Decision = serde_json::from_slice(&blob).unwrap();
    assert!(read.map_truncated);
    assert!(read.ranges.len() <= TRACE_RECORDS);
    assert!(read.exact_map().is_none());
}
