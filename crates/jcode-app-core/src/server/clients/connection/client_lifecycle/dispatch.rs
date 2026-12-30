//! Routes a decoded request to the handler for its domain.
//!
//! `route_of` matches every `Request` variant, so adding one without deciding
//! where it belongs does not compile.

use super::*;

enum Route {
    /// Answered before acknowledgment, never routed here.
    Early,
    Turn,
    Session,
    Attach,
    Settings,
    RuntimeCommand,
    Actions,
}

fn route_of(request: &Request) -> Route {
    match request {
        Request::ClientFocus { .. }
        | Request::ConfigureTools { .. }
        | Request::EditQueuedPrompt { .. }
        | Request::ForceStopTurn { .. }
        | Request::GetQueuedPrompts { .. }
        | Request::InterruptQueuedPrompt { .. }
        | Request::InterruptQueuedPrompts { .. }
        | Request::ListTools { .. }
        | Request::QueuePrompt { .. }
        | Request::RemoveQueuedPrompt { .. }
        | Request::ReorderQueuedPrompts { .. }
        | Request::ScreenContext { .. }
        | Request::SessionContextBreakdown { .. }
        | Request::SessionShakeTools { .. }
        | Request::SetQueuedPromptEditing { .. }
        | Request::SetQueuedPromptMode { .. }
        | Request::ToolResult { .. } => Route::Early,
        Request::BackgroundTasks { .. }
        | Request::BackgroundTool { .. }
        | Request::Cancel { .. }
        | Request::CancelRollout { .. }
        | Request::FinishNow { .. }
        | Request::RetryEgress { .. }
        | Request::CancelSoftInterrupts { .. }
        | Request::Message { .. }
        | Request::SoftInterrupt { .. } => Route::Turn,
        Request::Clear { .. }
        | Request::CloseSession { .. }
        | Request::DesktopStateGet { .. }
        | Request::DesktopStatePut { .. }
        | Request::DesktopStateSubscribe { .. }
        | Request::DesktopStateWatchActivity { .. }
        | Request::GetState { .. }
        | Request::GetTodos { .. }
        | Request::OpenrigHostIdentity { .. }
        | Request::Ping { .. }
        | Request::PrepareDisconnect { .. }
        | Request::Rewind { .. }
        | Request::RewindTranscript { .. }
        | Request::RewindUndo { .. } => Route::Session,
        Request::DebugCommand { .. }
        | Request::GetCompactedHistory { .. }
        | Request::GetHistory { .. }
        | Request::GetHistoryImageChunk { .. }
        | Request::GetHistoryPage { .. }
        | Request::GetPromptPreviews { .. }
        | Request::GetModelCatalog { .. }
        | Request::GetSessionImage { .. }
        | Request::ListSessionImages { .. }
        | Request::Reload { .. }
        | Request::ResumeSession { .. }
        | Request::Subscribe { .. }
        | Request::UpgradeRuntime { .. } => Route::Attach,
        Request::AccountUsage { .. }
        | Request::GetUsageStats { .. }
        | Request::ProviderUsage { .. }
        | Request::CancelPendingModelChange { .. }
        | Request::CycleModel { .. }
        | Request::InvalidateAnthropicUsage { .. }
        | Request::InvalidateOpenAiUsage { .. }
        | Request::NotifyAuthChanged { .. }
        | Request::PersistSession { .. }
        | Request::RefreshAuth { .. }
        | Request::RefreshModels { .. }
        | Request::SetCompactionMode { .. }
        | Request::SetContextCap { .. }
        | Request::SetCompactionThreshold { .. }
        | Request::SetModel { .. }
        | Request::SetPremiumMode { .. }
        | Request::SetReasoningEffort { .. }
        | Request::SetRoute { .. }
        | Request::SetServiceTier { .. }
        | Request::SetSpawnGrant { .. }
        | Request::SetSessionEnv { .. }
        | Request::SetSessionName { .. }
        | Request::SetSessionMcp { .. }
        | Request::SetSpeedMode { .. }
        | Request::SetTransport { .. }
        | Request::SwitchAnthropicAccount { .. }
        | Request::SwitchOpenAiAccount { .. } => Route::Settings,
        Request::RuntimeCommand { .. } => Route::RuntimeCommand,
        Request::AgentCapabilities { .. }
        | Request::AgentContext { .. }
        | Request::AgentRegister { .. }
        | Request::AgentTask { .. }
        | Request::AppletAction { .. }
        | Request::AskUserResponse { .. }
        | Request::ReplyWithAttachments { .. }
        | Request::ClientAskOpen { .. }
        | Request::ClientAskUpdate { .. }
        | Request::ClientAskWithdraw { .. }
        | Request::ClientAskList { .. }
        | Request::ClientDebugCommand { .. }
        | Request::ClientDebugResponse { .. }
        | Request::CloseApplet { .. }
        | Request::CommApprovePlan { .. }
        | Request::CommAssignNext { .. }
        | Request::CommAssignRole { .. }
        | Request::CommAssignTask { .. }
        | Request::CommAwaitMembers { .. }
        | Request::CommChannelMembers { .. }
        | Request::CommFocusSession { .. }
        | Request::CommList { .. }
        | Request::CommListChannels { .. }
        | Request::CommListModels { .. }
        | Request::CommListSessions { .. }
        | Request::CommListSwarms { .. }
        | Request::CommMessage { .. }
        | Request::CommPlanStatus { .. }
        | Request::CommProposePlan { .. }
        | Request::CommRead { .. }
        | Request::CommReadContext { .. }
        | Request::CommRejectPlan { .. }
        | Request::CommReport { .. }
        | Request::CommResyncPlan { .. }
        | Request::CommSetSwarmLabel { .. }
        | Request::CommShare { .. }
        | Request::CommBudget { .. }
        | Request::CommSpawn { .. }
        | Request::CommStatus { .. }
        | Request::CommStop { .. }
        | Request::CommSubscribeChannel { .. }
        | Request::CommSummary { .. }
        | Request::CommTaskControl { .. }
        | Request::CommUnsubscribeChannel { .. }
        | Request::CommWorkerControl { .. }
        | Request::Compact { .. }
        | Request::GetSideQuestionHistory { .. }
        | Request::InputShell { .. }
        | Request::ListSideQuestions { .. }
        | Request::NotifySession { .. }
        | Request::PromoteSideQuestion { .. }
        | Request::RenameSession { .. }
        | Request::ResumeAllSessions { .. }
        | Request::RoutingGateAnswer { .. }
        | Request::RoutingIntent { .. }
        | Request::RoutingView { .. }
        | Request::SetRoutingMultiplier { .. }
        | Request::ListSkills { .. }
        | Request::RunSubagent { .. }
        | Request::SetAgentModel { .. }
        | Request::SetFeature { .. }
        | Request::SetSessionSaved { .. }
        | Request::SetSubagentModel { .. }
        | Request::Split { .. }
        | Request::SplitSideQuestion { .. }
        | Request::StdinResponse { .. }
        | Request::Transcript { .. }
        | Request::Transfer { .. }
        | Request::TriggerMemoryExtraction { .. }
        | Request::VoiceActivity { .. } => Route::Actions,
    }
}

impl ClientConnection {
    pub(super) async fn route(
        &mut self,
        request: Request,
        ctx: RequestContext<'_>,
    ) -> Result<Outcome> {
        let request = match request {
            Request::RoutingIntent { id, action } if action.is_route_pin() => {
                let event = super::super::route_pins::reply(
                    id,
                    &self.client_session_id,
                    self.provider.as_ref(),
                    self.peer.can_change_server_route_pin(),
                    action,
                );
                let _ = self.client_event_tx.send(event);
                return Ok(Outcome::Next);
            }
            request => request,
        };
        match route_of(&request) {
            Route::Early => unreachable!("{request:?} is answered before dispatch"),
            Route::Turn => self.turn_requests(request, ctx).await,
            Route::Session => self.session_requests(request).await,
            Route::Attach => self.attach_requests(request, ctx).await,
            Route::Settings => self.settings_requests(request).await,
            Route::RuntimeCommand => self.runtime_command_requests(request).await,
            Route::Actions => {
                let mut cx = actions::ActionCx::new(
                    &self.env,
                    &self.client_event_tx,
                    &self.agent,
                    &self.client_session_id,
                    self.client_is_processing,
                    &self.stdin_responses,
                    self.stdin_attachment.as_ref(),
                    &mut self.swarm_enabled,
                );
                cx.dispatch(request).await
            }
        }
    }
}

#[cfg(test)]
mod tests {
    /// `route_of` proves every request is placed. It cannot prove the placed
    /// handler has an arm for it, and a missing arm is a runtime panic on a
    /// client request. This reads both sides from source.
    #[test]
    fn every_routed_request_has_an_arm_in_its_handler() {
        let source = include_str!("dispatch.rs");
        let start = source.find("fn route_of").unwrap();
        let end = source.find("impl ClientConnection").unwrap();
        let table = &source[start..end];
        let handlers = [
            ("Turn", include_str!("turn_requests.rs")),
            ("Session", include_str!("session_requests.rs")),
            ("Attach", include_str!("attach_requests.rs")),
            ("Settings", include_str!("settings_requests.rs")),
            ("RuntimeCommand", include_str!("runtime_command.rs")),
            ("Actions", include_str!("actions.rs")),
        ];
        let mut routed = 0;
        for arm in table.split(',') {
            let Some((patterns, route)) = arm.split_once("=> Route::") else {
                continue;
            };
            let route = route.trim();
            let Some((_, handler)) = handlers.iter().find(|(name, _)| *name == route) else {
                assert_eq!(route, "Early", "unknown route {route}");
                continue;
            };
            for (at, _) in patterns.match_indices("Request::") {
                let name: String = patterns[at + "Request::".len()..]
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || *c == '_')
                    .collect();
                assert!(
                    handler.contains(&format!("Request::{name}")),
                    "Request::{name} is routed to {route} but that handler has no arm for it"
                );
                routed += 1;
            }
        }
        assert!(
            routed > 100,
            "route table was not parsed: {routed} variants"
        );
    }
}
