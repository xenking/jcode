use crate::protocol::Request;

/// Extract the session_id from a Comm* request that carries one, so the
/// lightweight control path can ensure swarm membership before dispatching.
/// Returns None for requests that do not reference a swarm session.
pub(super) fn comm_request_session_id(request: &Request) -> Option<&str> {
    match request {
        Request::CommShare { session_id, .. }
        | Request::CommRead { session_id, .. }
        | Request::CommMessage {
            from_session: session_id,
            ..
        }
        | Request::CommList { session_id, .. }
        | Request::CommListChannels { session_id, .. }
        | Request::CommListSwarms { session_id, .. }
        | Request::CommListSessions { session_id, .. }
        | Request::CommFocusSession { session_id, .. }
        | Request::CommSetSwarmLabel { session_id, .. }
        | Request::CommChannelMembers { session_id, .. }
        | Request::CommProposePlan { session_id, .. }
        | Request::CommApprovePlan { session_id, .. }
        | Request::CommRejectPlan { session_id, .. }
        | Request::CommBudget { session_id, .. }
        | Request::CommSpawn { session_id, .. }
        | Request::CommListModels { session_id, .. }
        | Request::CommStop { session_id, .. }
        | Request::CommWorkerControl { session_id, .. }
        | Request::CommAssignRole { session_id, .. }
        | Request::CommSummary { session_id, .. }
        | Request::CommStatus { session_id, .. }
        | Request::CommReport { session_id, .. }
        | Request::CommPlanStatus { session_id, .. }
        | Request::CommReadContext { session_id, .. }
        | Request::CommResyncPlan { session_id, .. }
        | Request::CommAssignTask { session_id, .. }
        | Request::CommAssignNext { session_id, .. }
        | Request::CommTaskControl { session_id, .. }
        | Request::CommSubscribeChannel { session_id, .. }
        | Request::CommUnsubscribeChannel { session_id, .. }
        | Request::CommAwaitMembers { session_id, .. } => Some(session_id),
        _ => None,
    }
}
