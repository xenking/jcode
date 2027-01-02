use super::*;

fn release(model: &str) -> Option<(&str, u16, u16)> {
    let (family, version) = model.split_at(model.find(|c: char| c.is_ascii_digit())?);
    if !family.ends_with('-') || family.contains([':', '@', '/']) {
        return None;
    }
    let (major, minor) = version.split_once(['-', '.'])?;
    if major.len() > 2 || minor.len() > 2 {
        return None;
    }
    match (major.parse(), minor.parse()) {
        (Ok(major), Ok(minor)) => Some((family, major, minor)),
        _ => None,
    }
}

impl Agent {
    pub(crate) fn needs_model_selection(&self) -> bool {
        self.unavailable_model.is_some()
    }

    pub(crate) fn ensure_model_selected(&self) -> Result<()> {
        if let Some(model) = &self.unavailable_model {
            anyhow::bail!(
                "Saved model '{model}' is unavailable on its saved route. Select a model with /model before sending a request."
            );
        }
        Ok(())
    }

    pub(super) fn upgrade_saved_model(&mut self, saved: &str) -> Option<()> {
        let (family, major, minor) = release(saved)?;
        let method = self
            .session
            .route_api_method()
            .or(self.session.provider_key())?;
        let routes = self.provider.model_routes();
        if routes
            .iter()
            .any(|r| r.api_method == method && r.model == saved)
        {
            return None;
        }
        let (_, next) = routes
            .iter()
            .filter(|r| r.available && r.api_method == method)
            .filter_map(|r| {
                let (name, a, b) = release(&r.model)?;
                (name == family && (a, b) > (major, minor)).then_some(((a, b), r))
            })
            .max_by_key(|(version, _)| *version)?;
        let selection = crate::provider::RouteSelection::from_model_route(next);
        if let Err(error) = self.provider.set_route_selection(&selection) {
            logging::debug(&format!(
                "Cannot select a newer model on the saved route: {error}"
            ));
            return None;
        }
        let next = &selection.model;
        if self.provider.model() != *next
            || selection
                .account_label()
                .is_some_and(|label| self.provider.oauth_account_label().as_deref() != Some(label))
        {
            return None;
        }
        if self.session.allow_account_failover {
            self.provider.set_account_failover_for(next, method, true);
        }
        if self.session.allow_model_fallback {
            self.provider
                .set_automatic_model_fallback_for(next, Some(method));
        }
        self.session.apply_route(crate::session::Route {
            model: Some(next.clone()),
            provider_session_id: None,
            ..self.session.route()
        });
        logging::info(&format!(
            "Restored session on newer model '{next}' instead of unavailable '{saved}'"
        ));
        Some(())
    }
}
