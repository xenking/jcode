use crate::protocol::ServerEvent;
use jcode_usage_types::UsageStatsQuery;

pub(super) async fn reply(id: u64, query: UsageStatsQuery) -> ServerEvent {
    let stats = tokio::task::spawn_blocking(move || jcode_base::request_usage::stats(&query))
        .await
        .map_err(|error| error.to_string())
        .and_then(|result| result.map_err(|error| error.to_string()));
    match stats {
        Ok(stats) => ServerEvent::UsageStats { id, stats },
        Err(message) => ServerEvent::Error {
            id,
            message,
            retry_after_secs: None,
        },
    }
}
