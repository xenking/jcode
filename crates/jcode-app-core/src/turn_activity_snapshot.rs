use super::*;

impl SessionState {
    pub(super) fn parked_ask_call(&self) -> Option<&str> {
        let mut waits = self.participants.values().filter_map(|p| match p {
            Participant::AskWait { call } => Some(call),
            _ => None,
        });
        let call = waits.next()?;
        if waits.next().is_some() {
            return None;
        }
        let mut admission = false;
        let mut execution = false;
        self.participants
            .values()
            .all(|p| match p {
                Participant::Admission | Participant::QueueResume => {
                    !std::mem::replace(&mut admission, true)
                }
                Participant::Execution => !std::mem::replace(&mut execution, true),
                Participant::Tool { call: owned, .. } => owned == call,
                Participant::AskWait { .. } => true,
                Participant::RolloutWait { .. } | Participant::Boundary { .. } => false,
            })
            .then_some(call)
    }

    pub(super) fn waiting_rollout(&self) -> Option<&str> {
        let mut admissions = 0;
        let mut executions = 0;
        let mut executing = false;
        let mut foreground = false;
        let (rollout, call) =
            self.participants
                .values()
                .find_map(|participant| match participant {
                    Participant::RolloutWait { rollout, call } => Some((rollout, call)),
                    _ => None,
                })?;
        for participant in self.participants.values() {
            match participant {
                Participant::Admission | Participant::QueueResume => admissions += 1,
                Participant::Execution => executions += 1,
                Participant::Tool {
                    name,
                    call: owned,
                    foreground: outer,
                } if name == ROLLOUT_WAIT_TOOL && call == owned => {
                    let seen = if *outer {
                        &mut foreground
                    } else {
                        &mut executing
                    };
                    if *seen {
                        return None;
                    }
                    *seen = true;
                }
                Participant::RolloutWait {
                    rollout: other,
                    call: owned,
                } if rollout == other && call == owned => (),
                _ => return None,
            }
        }
        (admissions <= 1 && executions <= 1 && foreground && executing).then_some(rollout)
    }

    pub(super) fn snapshot(&self, session_id: &str) -> SessionActivity {
        let active = !self.participants.is_empty();
        let waiting_rollout = self.waiting_rollout().map(str::to_owned);
        let tool = self.participants.values().rev().find_map(|p| match p {
            Participant::Tool { name, .. } => Some(name.as_str()),
            _ => None,
        });
        let (phase, reason) = if self.checkpointed {
            (
                TurnPhase::Checkpointed,
                "durable checkpoint acknowledged".into(),
            )
        } else if let Some(error) = &self.checkpoint_error {
            (
                TurnPhase::CheckpointRequested,
                format!("checkpoint save failed: {error}"),
            )
        } else if self.checkpoint_requested {
            (
                TurnPhase::CheckpointRequested,
                match tool {
                    Some(tool) => format!("checkpoint requested while in tool {tool}"),
                    None if active => "checkpoint requested from admitted turn".into(),
                    None => "turn ended without checkpoint acknowledgement".into(),
                },
            )
        } else if let Some(rollout) = &waiting_rollout {
            (
                TurnPhase::RolloutWaiting,
                format!("passively waiting for rollout {rollout}"),
            )
        } else if self.parked_ask_call().is_some() {
            (
                TurnPhase::AskBlocked,
                "waiting for user answer, checkpointable on interruption".into(),
            )
        } else if let Some(tool) = tool {
            (TurnPhase::InTool, format!("executing tool {tool}"))
        } else if active {
            (
                TurnPhase::Admitted,
                "turn owns admission or publication lease".into(),
            )
        } else {
            (TurnPhase::Terminal, "all turn participants released".into())
        };
        SessionActivity {
            session_id: session_id.to_owned(),
            phase,
            reason,
            active,
            checkpoint_pending: self.checkpoint_requested && !self.checkpointed,
            waiting_rollout,
            turn_age_secs: self.started.map(|started| started.elapsed().as_secs()),
            checkpoint_error: self.checkpoint_error.clone(),
        }
    }
}
