use super::{REQUEST_ID, Request, ServerEvent, ToolOutput, ensure_success, send_request};
use anyhow::Result;
use jcode_base::worker_budget;
use jcode_session_types::budget::{BudgetAction, BudgetDelta};

pub(crate) async fn request_provider_budget(worker: &str, used: u32, limit: u32) -> Result<()> {
    let requests = used.saturating_sub(limit).saturating_add(1);
    execute(
        worker.to_owned(),
        BudgetAction::Request {
            extra: BudgetDelta {
                requests,
                ..Default::default()
            },
            reason: format!("Provider request limit reached ({used}/{limit})."),
            remaining_work: "Resume the pending provider round in the same worker session.".into(),
        },
    )
    .await?;
    Ok(())
}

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
                text.push_str(&format!(
                    "\nBudget {}: tool_calls {}/{}, runtime_secs {}/{}",
                    status.worker,
                    meter.usage.tool_calls,
                    cap(meter.tool_call_limit),
                    meter.usage.runtime_secs,
                    cap(meter.runtime_secs_limit)
                ));
                if let Some(limit) = meter.request_limit {
                    text.push_str(&format!(", requests {}/{limit}", meter.usage.requests));
                }
                if let Some(request) = status.request {
                    text.push_str(&format!(
                        "; pending {} with {} (+{} calls, +{} seconds, +{} provider requests)",
                        request.id,
                        request.coordinator,
                        request.extra.tool_calls,
                        request.extra.runtime_secs,
                        request.extra.requests
                    ));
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

#[cfg(test)]
mod tests {
    use super::*;
    use jcode_session_types::budget::{BudgetDelta, BudgetRequest};
    use jcode_session_types::{SpawnGrant, SpawnLimits};

    #[test]
    fn status_shows_pending_terms_only_for_visible_sessions() {
        let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
        let grant = SpawnGrant {
            limits: SpawnLimits {
                tool_calls: Some(2),
                ..Default::default()
            },
            ..Default::default()
        };
        for worker in ["visible-worker", "other-worker"] {
            worker_budget::register_spawn(worker, Some(&grant)).unwrap();
            assert!(
                worker_budget::admit_tool(worker, false)
                    .unwrap()
                    .owns_tool_calls()
            );
            worker_budget::submit(BudgetRequest {
                id: format!("budget-{worker}"),
                worker: worker.into(),
                coordinator: "root".into(),
                extra: BudgetDelta {
                    tool_calls: 1,
                    ..Default::default()
                },
                reason: "Need one more check".into(),
                remaining_work: "Run the check".into(),
            })
            .unwrap();
        }
        let output = with_status("Swarm status".into(), ["root", "visible-worker"]).output;
        assert!(
            output.contains("Budget visible-worker: tool_calls 1/2"),
            "{output}"
        );
        assert!(
            output.contains("pending budget-visible-worker with root"),
            "{output}"
        );
        assert!(!output.contains("other-worker"), "{output}");
    }
}
