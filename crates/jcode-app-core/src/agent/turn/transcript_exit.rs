use crate::{
    agent::Agent,
    server::harness_listener::federation::governance::{self, TurnOutcome},
    turn_cancel_registry::TurnInterruptionReason,
};

impl Agent {
    /// Emit the turn-level transcript records from the exit that knows the
    /// outcome. Non-observed sessions pay one atomic observation check.
    pub(crate) fn finish_transcript_turn(&mut self, error: Option<&anyhow::Error>) {
        self.turn_serving_model = None;
        if !governance::observes(self.session.id()) {
            return;
        }
        self.finish_transcript_turn_observed(error, Some(self.provider_model()));
    }

    /// Finalize a turn whose exit already checked observation and captured
    /// the serving model before failover restored the selected route.
    pub(crate) fn finish_transcript_turn_observed(
        &mut self,
        error: Option<&anyhow::Error>,
        model: Option<String>,
    ) {
        self.turn_serving_model = None;
        let Some(model) = model else {
            return;
        };
        let interruption = crate::turn_cancel_registry::take_interruption(self.session.id());
        let outcome = match interruption {
            Some(TurnInterruptionReason::Cancel) => TurnOutcome::Interrupted,
            Some(TurnInterruptionReason::Reload) => TurnOutcome::Suspended,
            None => match error {
                Some(error) => TurnOutcome::Failed(format!("{error:#}")),
                None => TurnOutcome::Completed,
            },
        };
        governance::turn_finished(&self.session, outcome, Some(model));
    }

    /// A supervisor force stop aborts the turn future before its exit runs.
    /// Close an open observed turn as interrupted from the abort path.
    pub(crate) fn finish_force_stopped_transcript_turn(&mut self) {
        let served = self.turn_serving_model.take();
        if !governance::observes(self.session.id()) {
            return;
        }
        let _dropped_reason = crate::turn_cancel_registry::take_interruption(self.session.id());
        let model = served.unwrap_or_else(|| self.transcript_model());
        governance::turn_finished(&self.session, TurnOutcome::Interrupted, Some(model));
    }

    /// Emit records for a message inserted outside the normal add funnel.
    pub(crate) fn record_inserted_transcript_message(
        &self,
        message: &crate::session::StoredMessage,
    ) {
        governance::inserted_message_stored(&self.session, message);
    }
}
