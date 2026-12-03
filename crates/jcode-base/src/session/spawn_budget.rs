use super::Session;
use anyhow::Result;
use jcode_session_types::{SpawnLimitKind, SpawnUsage};

impl Session {
    pub fn spawn_usage(&self) -> SpawnUsage {
        self.spawn_usage
    }

    pub fn reserve_spawn_request(&mut self) -> Result<()> {
        self.spawn_usage.requests = self.spawn_usage.requests.saturating_add(1);
        self.save()
    }

    pub fn book_spawn_attempt(
        &mut self,
        prompt: u64,
        output: u64,
        cost_micros: Option<u64>,
    ) -> Result<()> {
        self.spawn_usage.include(SpawnUsage {
            prompt_tokens: prompt,
            output_tokens: output,
            known_cost_usd_micros: cost_micros.unwrap_or(0),
            unknown_cost_attempts: u64::from(cost_micros.is_none()),
            ..SpawnUsage::default()
        });
        self.save()
    }

    pub fn stop_spawn_budget(&mut self, reason: SpawnLimitKind) -> Result<()> {
        if self.spawn_usage.stopped_by.is_none() {
            self.spawn_usage.stopped_by = Some(reason);
            self.save()?;
        }
        Ok(())
    }
}
