use super::Session;
use anyhow::Result;
use jcode_session_types::{SpawnAttemptCost, SpawnLimitKind, SpawnLimits, SpawnUsage};

impl Session {
    pub fn spawn_limits(&self) -> Option<SpawnLimits> {
        self.spawn_grant.as_ref().map(|grant| grant.limits)
    }

    pub fn spawn_usage(&self) -> SpawnUsage {
        self.spawn_usage
    }

    pub fn historical_spawn_usage(&self) -> SpawnUsage {
        let usage = self.token_usage_totals();
        // Legacy transcripts do not record the serving model, tier or credential
        // per attempt. Count their tokens without inventing historical prices.
        let unpriced_attempts = u64::try_from(usage.messages_with_token_usage).unwrap_or(u64::MAX);
        SpawnUsage {
            requests: unpriced_attempts.saturating_add(usage.unknown_attempts),
            prompt_tokens: usage.cache_prompt_tokens.unwrap_or(usage.input_tokens),
            output_tokens: usage.output_tokens,
            unpriced_attempts,
            unknown_cost_attempts: usage.unknown_attempts,
            ..SpawnUsage::default()
        }
    }

    /// Saved before the request is dispatched: the request counts, and stays
    /// unsettled until its usage is booked.
    pub fn reserve_spawn_request(&mut self) -> Result<()> {
        if self.is_swarm_worker() && self.spawn_grant().is_none() && self.spawn_usage.is_empty() {
            self.spawn_usage = self.historical_spawn_usage();
        }
        self.spawn_usage.requests = self.spawn_usage.requests.saturating_add(1);
        self.spawn_usage.unsettled_attempts = self.spawn_usage.unsettled_attempts.saturating_add(1);
        self.save()
    }

    pub fn book_spawn_attempt(
        &mut self,
        prompt: u64,
        output: u64,
        cost: SpawnAttemptCost,
    ) -> Result<()> {
        self.spawn_usage.unsettled_attempts = self.spawn_usage.unsettled_attempts.saturating_sub(1);
        let mut usage = SpawnUsage {
            prompt_tokens: prompt,
            output_tokens: output,
            ..SpawnUsage::default()
        };
        match cost {
            SpawnAttemptCost::Metered(micros) => usage.known_cost_usd_micros = micros,
            SpawnAttemptCost::ApiEquivalent(micros) => {
                usage.api_equivalent_usd_micros = Some(micros)
            }
            SpawnAttemptCost::Unpriced => usage.unpriced_attempts = 1,
            SpawnAttemptCost::MissingUsage => usage.unknown_cost_attempts = 1,
            SpawnAttemptCost::NotSent => {}
        }
        self.spawn_usage.include(usage);
        self.save()
    }

    /// Before another round: a reservation never booked belongs to an attempt
    /// the daemon or the turn lost mid-flight. It may have been billed, so its
    /// cost is unknown.
    pub fn settle_interrupted_spawn_attempts(&mut self) -> Result<()> {
        let interrupted = std::mem::take(&mut self.spawn_usage.unsettled_attempts);
        if interrupted == 0 {
            return Ok(());
        }
        self.spawn_usage.unknown_cost_attempts = self
            .spawn_usage
            .unknown_cost_attempts
            .saturating_add(interrupted);
        self.save()
    }

    /// Lift a stop for `reason`, once the limit that caused it has been raised.
    pub fn resume_spawn_budget(&mut self, reason: SpawnLimitKind) -> Result<()> {
        if self.spawn_usage.stopped_by == Some(reason) {
            self.spawn_usage.stopped_by = None;
            self.save()?;
        }
        Ok(())
    }

    pub fn stop_spawn_budget(&mut self, reason: SpawnLimitKind) -> Result<()> {
        if self.spawn_usage.stopped_by.is_none() {
            self.spawn_usage.stopped_by = Some(reason);
            self.save()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{Session, SpawnAttemptCost};

    #[test]
    fn spawn_budget_reservation_lost_before_booking_restores_as_unknown_cost() {
        let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
        let id = "session_spawn_budget_unsettled";
        let mut session = Session::create_with_id(id.into(), None, None);
        session.add_message(
            crate::message::Role::User,
            vec![crate::message::ContentBlock::Text {
                text: "work".into(),
                cache_control: None,
            }],
        );
        session.reserve_spawn_request().unwrap();
        session
            .book_spawn_attempt(10, 2, SpawnAttemptCost::Metered(5))
            .unwrap();
        session.reserve_spawn_request().unwrap();

        // The daemon died after dispatch, before booking.
        let mut restored = Session::load(id).unwrap();
        assert_eq!(restored.spawn_usage().unsettled_attempts, 1);
        restored.settle_interrupted_spawn_attempts().unwrap();
        let usage = Session::load(id).unwrap().spawn_usage();
        assert_eq!(
            (usage.requests, usage.unsettled_attempts),
            (2, 0),
            "{usage:?}"
        );
        assert_eq!(
            (usage.known_cost_usd_micros, usage.unknown_cost_attempts),
            (5, 1),
            "{usage:?}"
        );
    }

    #[test]
    fn swarm_usage_persists_estimates_separately_and_labels_them_not_billed() {
        let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
        let id = "session_spawn_budget_estimated";
        let mut session = Session::create_with_id(id.into(), None, None);
        session.mark_swarm_worker();
        session.save_prepared().unwrap();
        for cost in [
            SpawnAttemptCost::ApiEquivalent(320),
            SpawnAttemptCost::Metered(80),
            SpawnAttemptCost::Unpriced,
            SpawnAttemptCost::MissingUsage,
        ] {
            session.reserve_spawn_request().unwrap();
            session.book_spawn_attempt(8, 3, cost).unwrap();
        }
        let usage = Session::load(id).unwrap().spawn_usage();
        assert_eq!(usage.cost_for_budget(), 400);
        assert_eq!(usage.unpriced_attempts, 1);
        assert_eq!(usage.unknown_cost_attempts, 1);
        let rendered = jcode_session_types::SwarmUsage {
            own: usage,
            subtree: usage,
        }
        .to_string();
        assert!(
            rendered.contains("320/320 µUSD API-equivalent estimate (not billed)"),
            "{rendered}"
        );
        assert!(
            rendered.contains("80/80 µUSD at metered rates"),
            "{rendered}"
        );
        assert!(
            rendered.contains("1/1 attempts without a tariff"),
            "{rendered}"
        );
        assert!(
            rendered.contains("1/1 attempts at unknown cost"),
            "{rendered}"
        );
    }

    #[test]
    fn unbounded_swarm_worker_seeds_legacy_usage_once_before_pricing_new_attempts() {
        use crate::message::{ContentBlock, Role};
        let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
        let id = "session_spawn_budget_legacy";
        let mut session = Session::create_with_id(id.into(), None, None);
        session.mark_swarm_worker();
        session.add_message_ext(
            Role::Assistant,
            vec![ContentBlock::Text {
                text: "Old reply".into(),
                cache_control: None,
            }],
            None,
            Some(jcode_session_types::StoredTokenUsage {
                prompt_tokens: Some(12),
                input_tokens: 8,
                output_tokens: 3,
                cache_read_input_tokens: Some(4),
                cache_creation_input_tokens: None,
                request_elapsed_ms: None,
                attempt_timings: vec![],
                partial: false,
                response_only: false,
                unpriced: false,
                metered_cost_nanos: None,
            }),
        );
        for _ in 0..2 {
            session.reserve_spawn_request().unwrap();
            session
                .book_spawn_attempt(10, 1, SpawnAttemptCost::ApiEquivalent(5))
                .unwrap();
        }
        let usage = Session::load(id).unwrap().spawn_usage();
        assert_eq!(
            (usage.requests, usage.prompt_tokens, usage.output_tokens),
            (3, 32, 5)
        );
        assert_eq!(usage.unpriced_attempts, 1);
        assert_eq!(usage.api_equivalent_usd_micros, Some(10));
    }
}
