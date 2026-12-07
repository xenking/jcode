use super::*;
use crate::request_usage::{RequestRecord, record_at};

#[test]
fn query_counts_reported_usage_across_reopens_and_keeps_old_rows() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("test.sqlite3");
    let query = UsageStatsQuery {
        since_ms: Some(1000),
        until_ms: Some(3000),
        session_ids: vec!["s".into(), "s".into()],
        group_by_session: true,
    };
    assert_eq!(stats_at(&path, &query).unwrap(), UsageStats::default());

    {
        let db = open(&path).unwrap();
        // Insert using the unmodified old writer's columns and timestamps.
        db.execute_batch(
            "INSERT INTO requests VALUES
            ('old','s','1970-01-01T00:00:01+00:00','Claude','old','',3,2,1,NULL,0),
            ('foreign','other','1970-01-01T00:00:02+00:00','Claude','old','',7,7,7,NULL,0),
            ('later','s','1970-01-01T00:00:03+00:00','Claude','later','',9,9,9,NULL,0);",
        )
        .unwrap();
    }
    let row = RequestRecord {
        request_id: "written".into(),
        session_id: "s".into(),
        provider: "OpenAI".into(),
        model: "new".into(),
        api_method: "openai-oauth".into(),
        cached_input: 8,
        uncached_input: 7,
        output: 4,
        cache_write: Some(5),
        cost_micros: Some(19),
        estimated_cost: true,
        miss_reason: None,
        missed_tokens: 0,
    };
    record_at(&path, &row).unwrap();
    record_at(
        &path,
        &RequestRecord {
            cache_write: Some(7),
            ..row
        },
    )
    .unwrap();
    open(&path)
        .unwrap()
        .execute(
            "UPDATE requests SET at='1970-01-01T00:00:02+00:00' WHERE request_id='written'",
            [],
        )
        .unwrap();

    let stats = stats_at(&path, &query).unwrap();
    assert_eq!(stats.by_model.len(), 2);
    assert_eq!(stats.by_session.len(), 1);
    assert_eq!(stats.by_session[0].model, "new");
    assert_eq!(stats.by_session[0].totals, stats.total);
    assert_eq!(
        stats.total,
        UsageTotals {
            requests: 2,
            input_tokens: 4,
            output_tokens: 5,
            cache_read_tokens: 11,
            cache_write_tokens: 5,
            cache_write_reported_requests: 1,
            cost_micros: Some(19),
            priced_requests: 1,
            estimated_cost_requests: 1,
            cache_hit_ratio: Some(11.0 / 15.0),
        }
    );
    let total = stats_at(&path, &UsageStatsQuery::default()).unwrap();
    assert_eq!(total.total.requests, 4);
    assert!(total.by_session.is_empty());
}
