use super::{read_frame, write_json_line};
use anyhow::{Result, ensure};
use jcode_harness_api::{ApiEvent, ApiRequest, ClientFrame, ErrorCode, UsageStats};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};
use tokio::io::BufReader;

pub(super) async fn query(socket: &Path, request: Value) -> ApiEvent {
    let Ok(ClientFrame {
        request: ApiRequest::GetUsageStats { query },
        ..
    }) = serde_json::from_value(request)
    else {
        return ApiEvent::Error {
            code: ErrorCode::InvalidRequest,
            message: "Invalid usage stats query".into(),
        };
    };

    let forward = async {
        let mut stream = jcode_transport::Stream::connect(socket).await?;
        write_json_line(
            &mut stream,
            &json!({"type":"get_usage_stats", "id":1, "query":query}),
        )
        .await?;
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        ensure!(
            read_frame(&mut reader, &mut line).await? > 0,
            "Missing usage stats reply"
        );
        let mut frame: Value = serde_json::from_str(&line)?;
        ensure!(frame["id"] == 1, "Mismatched usage stats reply");
        match frame["type"].as_str() {
            Some("usage_stats") => Ok(ApiEvent::UsageStats {
                stats: serde_json::from_value::<UsageStats>(frame["stats"].take())?,
            }),
            Some("error") => anyhow::bail!(
                "{}",
                frame["message"]
                    .as_str()
                    .unwrap_or("Usage stats unavailable")
            ),
            _ => anyhow::bail!("Unexpected usage stats reply"),
        }
    };
    let result: Result<ApiEvent> = match tokio::time::timeout(Duration::from_secs(8), forward).await
    {
        Ok(result) => result,
        Err(_) => Err(anyhow::anyhow!("Usage stats query timed out")),
    };
    result.unwrap_or_else(|error| ApiEvent::Error {
        code: ErrorCode::Internal,
        message: error.to_string(),
    })
}
