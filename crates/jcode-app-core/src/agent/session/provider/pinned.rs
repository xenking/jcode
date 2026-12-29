use super::*;

impl Agent {
    pub(crate) fn pinned_provider(
        &mut self,
        pin: &jcode_session_types::routing::RoutingRoutePin,
        build: impl FnOnce(&dyn crate::provider::Provider) -> Result<Arc<dyn crate::provider::Provider>>,
    ) -> Result<Arc<dyn crate::provider::Provider>> {
        let provider = if let Some(cached) = self
            .pinned_provider
            .as_ref()
            .filter(|cached| &cached.pin == pin)
        {
            Arc::clone(&cached.provider)
        } else {
            self.pinned_provider = None;
            let provider = build(self.provider.as_ref())?;
            self.pinned_provider = Some(super::PinnedProvider {
                pin: pin.clone(),
                provider: Arc::clone(&provider),
            });
            provider
        };
        if pin.scope == jcode_session_types::routing::RoutingRoutePinScope::Session {
            self.sync_pinned_settings(provider.as_ref())?;
        }
        Ok(provider)
    }

    /// Re-read session choices even for a cached fork. A pin to another
    /// credential must never inherit the selected login's premium speed.
    fn sync_pinned_settings(&self, pinned: &dyn Provider) -> Result<()> {
        use jcode_provider_core::SpeedMode;
        let selected = self.provider.as_ref();
        let api_account = selected.serving_api_key_account();
        let same_route = selected.model() == pinned.model()
            && api_account == pinned.serving_api_key_account()
            && selected.serving_oauth_account_label() == pinned.serving_oauth_account_label()
            && (api_account.is_some()
                || selected
                    .speed_route_identity()
                    .is_some_and(|id| pinned.speed_route_identity() == Some(id)));
        if !same_route {
            if pinned.speed_mode() != SpeedMode::Standard {
                Self::apply_speed_to_provider(pinned, SpeedMode::Standard)?;
            }
            return Ok(());
        }
        if let Some(effort) = self.session.reasoning_effort()
            && pinned.reasoning_effort().as_deref() != Some(effort)
        {
            pinned.set_reasoning_effort(effort)?;
            anyhow::ensure!(
                pinned.reasoning_effort().as_deref() == Some(effort)
                    && pinned.model() == selected.model(),
                "The pinned route did not apply the session reasoning effort"
            );
        }
        let mode = if let Some(choice) = self.session.speed_state().selection {
            anyhow::ensure!(
                self.speed_selection_matches(&choice)
                    && pinned.speed_route_identity().as_deref() == Some(choice.route.as_str()),
                "The saved speed belongs to a different credential route"
            );
            self.ensure_worker_speed_allowed(choice.mode)?;
            choice.mode
        } else {
            SpeedMode::Standard
        };
        if pinned.speed_mode() != mode {
            Self::apply_speed_to_provider(pinned, mode)?;
        }
        Ok(())
    }

    pub(crate) fn clear_pinned_provider(&mut self) {
        self.pinned_provider = None;
    }

    pub(crate) fn set_pinned_turn_route(
        &mut self,
        candidate: Arc<dyn crate::provider::Provider>,
        selection: &crate::provider::RouteSelection,
    ) -> Result<()> {
        anyhow::ensure!(
            self.turn_failover.is_none(),
            "A turn already has a serving override"
        );
        anyhow::ensure!(
            !Arc::ptr_eq(&self.provider, &candidate),
            "Cannot isolate pinned provider"
        );
        self.install_turn_provider(
            candidate,
            Arc::clone(&self.provider),
            Some(selection.runtime_key.stable_id()),
            Some(selection.api_method.clone()),
            super::TurnProviderSession::Restore(self.provider_session_id.clone()),
        )?;
        self.fail_fast_on_limits();
        Ok(())
    }
}
