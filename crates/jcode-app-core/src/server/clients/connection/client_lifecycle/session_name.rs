//! `set_session_name`: the name other sessions see on this session's swarm
//! messages and use to address it. An embedder (OpenRig) names a session after
//! the seat it serves, so a DM from it reads "DM from dev-qa@workshop".

use super::*;

const MAX_SESSION_NAME_CHARS: usize = 64;

/// A name is one token: it is matched exactly by `to_session`, and the
/// rendered "DM from <name>: body" must split back into sender and body.
pub(super) fn validate_session_name(name: &str) -> Result<&str, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("Session name must not be empty".into());
    }
    if name.chars().count() > MAX_SESSION_NAME_CHARS {
        return Err(format!(
            "Session name must be at most {MAX_SESSION_NAME_CHARS} characters"
        ));
    }
    if let Some(bad) = name
        .chars()
        .find(|c| !(c.is_alphanumeric() || matches!(c, '@' | '.' | '_' | '-')))
    {
        return Err(format!(
            "Session name may only use letters, digits, '@', '.', '_' and '-' (found {bad:?})"
        ));
    }
    Ok(name)
}

impl ClientConnection {
    pub(super) async fn set_session_name(&mut self, id: u64, name: String) {
        let result = self.apply_session_name(&name).await;
        send_client_event_best_effort(
            &self.client_event_tx,
            match result {
                Ok(()) => ServerEvent::Done { id },
                Err(message) => ServerEvent::Error {
                    id,
                    message,
                    retry_after_secs: None,
                },
            },
            "client_lifecycle: session name result",
        );
    }

    async fn apply_session_name(&mut self, name: &str) -> Result<(), String> {
        let name = validate_session_name(name)?.to_string();
        let session_id = self.client_session_id.clone();
        {
            let mut members = self.env.swarm_members.write().await;
            if let Some(holder) = members.values().find(|member| {
                member.session_id != session_id && member.friendly_name.as_deref() == Some(&name)
            }) {
                return Err(format!(
                    "Session name '{name}' is already used by {}",
                    holder.session_id
                ));
            }
            let Some(member) = members.get_mut(&session_id) else {
                return Err("Session is not a live swarm member".into());
            };
            member.friendly_name = Some(name.clone());
        }
        // Persist behind a running turn rather than refusing: the live name
        // already signs messages, and the stored one survives a restart.
        let agent = Arc::clone(&self.agent);
        let persist = move |agent: &mut crate::agent::Agent| {
            if let Err(error) = agent.set_session_short_name(name) {
                crate::logging::warn(&format!("could not persist session name: {error:#}"));
            }
        };
        if let Ok(mut guard) = agent.try_lock() {
            persist(&mut guard);
        } else {
            crate::runtime_activity::spawn(async move { persist(&mut *agent.lock().await) });
        }
        crate::session_list_cache::invalidate();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::validate_session_name;

    #[test]
    fn seat_addresses_are_valid_names() {
        assert_eq!(
            validate_session_name(" dev-qa@workshop "),
            Ok("dev-qa@workshop")
        );
        assert_eq!(
            validate_session_name("orch.lead@rig@host_1"),
            Ok("orch.lead@rig@host_1")
        );
    }

    #[test]
    fn names_that_would_not_round_trip_are_refused() {
        for bad in ["", "   ", "my boss", "a:b", "x\ny", &"n".repeat(65)] {
            assert!(validate_session_name(bad).is_err(), "{bad:?} accepted");
        }
    }
}
