use super::{REQUEST_ID, Request, ServerEvent, ToolOutput, ensure_success, send_request};
use anyhow::Result;
use jcode_base::worker_budget;
use jcode_session_types::budget::BudgetAction;
use std::fmt::Write;

pub(super) async fn execute(session_id: String, operation: BudgetAction) -> Result<ToolOutput> {
    let response = send_request(Request::CommBudget {
        id: REQUEST_ID,
        session_id,
        operation,
    })
    .await?;
    ensure_success(&response)?;
    match response {
        ServerEvent::RuntimeCommandResult { data, .. } => {
            Ok(ToolOutput::new(data.to_string()).with_structured(data))
        }
        _ => anyhow::bail!("Missing budget action result"),
    }
}

pub(super) fn with_status<'a>(
    mut text: String,
    visible_ids: impl IntoIterator<Item = &'a str>,
) -> ToolOutput {
    match worker_budget::status_for(visible_ids) {
        Ok(statuses) => {
            for status in statuses {
                let meter = status.meter;
                let cap = |limit: Option<u64>| {
                    limit.map_or_else(|| "unlimited".into(), |n| n.to_string())
                };
                let _ = write!(
                    text,
                    "\nBudget {}: tool_calls {}/{}, runtime_secs {}/{}",
                    status.worker,
                    meter.usage.tool_calls,
                    cap(meter.tool_call_limit),
                    meter.usage.runtime_secs,
                    cap(meter.runtime_secs_limit)
                );
                if let Some(request) = status.request {
                    let _ = write!(
                        text,
                        "; pending {} with {} (+{} calls, +{} seconds)",
                        request.id,
                        request.coordinator,
                        request.extra.tool_calls,
                        request.extra.runtime_secs
                    );
                }
            }
        }
        Err(error) => {
            crate::logging::warn(&format!("Could not read worker budget status: {error:#}"));
            text.push_str("\nWorker budget status unavailable.");
        }
    }
    ToolOutput::new(text)
}
