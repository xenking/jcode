use super::Delivery;
use crate::protocol::{AskKind, AskOption, AskQuestion};
use crate::tool::interactive::{self, AskRequest};
use jcode_base::worker_budget::{self, BudgetPhase, PendingBudget};
use jcode_session_types::budget::{BudgetDecision, BudgetRequest};

pub(super) fn provider_only(request: &BudgetRequest) -> bool {
    let extra = request.extra;
    extra.requests > 0 && extra.tool_calls == 0 && extra.runtime_secs == 0
}

impl Delivery {
    pub(super) fn offer_card(&self, pending: &PendingBudget) {
        let extra = pending.request.extra;
        let provider_only = provider_only(&pending.request);
        if provider_only && pending.phase() != BudgetPhase::Escalated {
            return;
        }
        let request = pending.request.clone();
        let amount = match extra.requests {
            1 if provider_only => "1 provider request".into(),
            requests if provider_only => format!("{requests} provider requests"),
            _ => format!(
                "{} tools, {} seconds and {} provider requests",
                extra.tool_calls, extra.runtime_secs, extra.requests
            ),
        };
        let question = format!(
            "Grant {amount} to {}?\nReason: {}\nRemaining: {}",
            request.worker, request.reason, request.remaining_work,
        );
        let delivery = self.clone();
        tokio::spawn(async move {
            let id = format!("ask-{}", request.id);
            if interactive::kind_of(&id).is_some() || !still_pending(&request) {
                return;
            }
            let card = AskRequest {
                requester: request.coordinator.clone(),
                call: request.id.clone(),
                questions: vec![AskQuestion {
                    question,
                    header: Some("Budget".into()),
                    options: ["Grant", "Deny"]
                        .into_iter()
                        .map(|label| AskOption {
                            label: label.into(),
                            description: None,
                        })
                        .collect(),
                    multi_select: false,
                    allow_other: false,
                    approval: None,
                }],
                kind: AskKind::Question,
                chain: Some(Vec::new()),
                direct: None,
                attach_wait: None,
                parks_turn: false,
            };
            let Ok(answer) = interactive::prepare_question(card).await else {
                return;
            };
            if !still_pending(&request) {
                return;
            }
            let Ok(answer) = answer.await else { return };
            let Some(answer) = answer.answers.as_ref().and_then(|a| a.first()) else {
                return;
            };
            let decision = match answer.selected.as_slice() {
                [choice] if choice == "Grant" => BudgetDecision::Grant {
                    extra: request.extra,
                },
                [choice] if choice == "Deny" => BudgetDecision::Deny {
                    reason: answer
                        .comments
                        .get("Deny")
                        .filter(|comment| !comment.trim().is_empty())
                        .cloned()
                        .unwrap_or_else(|| "Owner declined the extension".into()),
                },
                _ => return,
            };
            if let Err(error) = delivery
                .resolve(
                    &request.worker,
                    &request.coordinator,
                    &request.id,
                    &decision,
                    true,
                )
                .await
            {
                crate::logging::warn(&format!(
                    "Could not apply budget decision {}: {error:#}",
                    request.id
                ));
            }
        });
    }
}

fn still_pending(request: &BudgetRequest) -> bool {
    worker_budget::is_pending(request).unwrap_or_else(|error| {
        crate::logging::warn(&format!(
            "Could not check budget request {}: {error:#}",
            request.id
        ));
        false
    })
}

pub(super) fn close_card(request: &BudgetRequest, reason: &str) {
    let id = format!("ask-{}", request.id);
    if interactive::kind_of(&id).is_some()
        && let Err(error) = interactive::withdraw_ask(&request.coordinator, &id, reason.into())
    {
        crate::logging::debug(&format!("Budget card {id} closed concurrently: {error:#}"));
    }
}
