use super::*;

impl BridgeState {
    pub(super) fn federated_roster_frames(&self, event: &Value) -> Vec<ServerFrame> {
        let session_id = self.event_session_id();
        if event["session_id"].as_str() != Some(&session_id) {
            return Vec::new();
        }
        let event = match Self::daemon_list(event, "rows") {
            Ok(rows) => {
                ApiEvent::FederatedRoster(jcode_harness_api::RosterSnapshot { session_id, rows })
            }
            Err(message) => ApiEvent::Error {
                code: ErrorCode::Internal,
                message,
            },
        };
        vec![ServerFrame::event(event)]
    }

    pub(super) fn swarm_status_frames(
        &self,
        event: &Value,
        session_id: String,
    ) -> Vec<ServerFrame> {
        let members = match Self::daemon_list::<Value>(event, "members") {
            Ok(members) => members,
            Err(message) => {
                return vec![ServerFrame::event(ApiEvent::Error {
                    code: ErrorCode::Internal,
                    message,
                })];
            }
        };
        let updated_at_unix_ms = members
            .iter()
            .filter_map(|member| member["runtime"]["snapshot_at_unix_ms"].as_u64())
            .max()
            .unwrap_or_else(|| {
                // Older daemons have no publication stamp. Preserve
                // their receive order, including same-millisecond
                // transitions, rather than creating equal LWW keys.
                static LAST_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                LAST_MS.fetch_max(Self::now_ms(), std::sync::atomic::Ordering::Relaxed);
                LAST_MS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
            });
        let members = members
            .into_iter()
            .filter_map(|member| {
                Some(jcode_harness_api::SwarmMemberInfo {
                    session_id: member["session_id"].as_str()?.to_string(),
                    status: member["status"].as_str()?.to_string(),
                    parent_session_id: member["report_back_to_session_id"]
                        .as_str()
                        .map(str::to_owned),
                    agent_label: member["task_label"].as_str().map(str::to_owned),
                    spawn_grant: serde_json::from_value(member["runtime"]["spawn_grant"].clone())
                        .unwrap_or_else(|error| {
                            eprintln!("invalid swarm spawn grant: {error}");
                            None
                        }),
                    isolation: serde_json::from_value(member["runtime"]["isolation"].clone())
                        .unwrap_or_else(|error| {
                            eprintln!("invalid swarm isolation: {error}");
                            None
                        }),
                    working_dir: member["runtime"]["working_dir"].as_str().map(str::to_owned),
                    model: member["runtime"]["model"].as_str().map(str::to_owned),
                    pending_model: member["runtime"]["pending_model"]
                        .as_str()
                        .map(str::to_owned),
                    provider: member["runtime"]["provider"].as_str().map(str::to_owned),
                    effort: member["runtime"]["effort"].as_str().map(str::to_owned),
                })
            })
            .collect();
        vec![ServerFrame::event(ApiEvent::SwarmStatus {
            session_id,
            updated_at_unix_ms,
            members,
        })]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roster_rows_stay_with_the_attachment_and_keep_last_known_lifecycle() {
        let mut state = BridgeState {
            pending_attach_id: Some((1, 2, Some("coordinator".into()))),
            ..BridgeState::default()
        };
        let mut event = serde_json::json!({
            "type": "federated_roster",
            "session_id": "other_session",
            "rows": [{ "seat_id": "seat", "address": "fox@executor", "host": "executor",
                "execution": { "lifecycle": { "status": "running" }, "source_cursor": 7 },
                "link": "unreachable", "last_seen_unix_ms": 12345,
                "stop": { "status": "pending" }, "hosted_here": false }]
        });
        assert!(state.legacy_event_to_api(&event).is_empty());
        event["session_id"] = serde_json::json!("coordinator");
        let frames = state.legacy_event_to_api(&event);
        assert_eq!(frames.len(), 1);
        let ApiEvent::FederatedRoster(snapshot) = &frames[0].event else {
            panic!("expected a roster update: {:?}", frames[0].event);
        };
        assert_eq!(snapshot.session_id, "coordinator");
        assert_eq!(snapshot.rows[0].address, "fox@executor");
        assert_eq!(
            snapshot.rows[0].link,
            jcode_harness_api::RosterLink::Unreachable
        );
        assert_eq!(
            snapshot.rows[0].stop,
            Some(jcode_harness_api::RosterStop::Pending)
        );
        assert_eq!(
            snapshot.rows[0].execution.as_ref().unwrap().source_cursor,
            7
        );
        assert_eq!(
            snapshot.rows[0].execution.as_ref().unwrap().lifecycle,
            jcode_harness_api::RosterLifecycle::Running
        );
    }
}
