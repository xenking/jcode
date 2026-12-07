//! Expiry of imported account exhaustion: an exhausted account becomes
//! routable again when its exhausted quota window resets.

use super::MultiAccountProviderKind;
use super::cache::{account_known_exhausted, anthropic_usage_cache, openai_usage_cache};

/// Absolute expiry for an imported account exhaustion observation.
pub fn account_exhaustion_deadline(provider: MultiAccountProviderKind, label: &str) -> Option<u64> {
    if !account_known_exhausted(provider, label) {
        return None;
    }
    let now = chrono::Utc::now().timestamp_millis() as u64;
    let to_deadline = |reset: Option<&str>| {
        reset
            .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
            .and_then(|value| u64::try_from(value.timestamp_millis()).ok())
            .filter(|deadline| *deadline > now)
    };
    let key = format!("label:{}", label.trim());
    let reset = match provider {
        MultiAccountProviderKind::Anthropic => {
            anthropic_usage_cache().try_lock().ok().and_then(|data| {
                let data = data.get(&key)?;
                [
                    (data.five_hour, data.five_hour_resets_at.as_deref()),
                    (data.seven_day, data.seven_day_resets_at.as_deref()),
                ]
                .into_iter()
                .filter(|(ratio, _)| *ratio >= 0.99)
                .filter_map(|(_, reset)| to_deadline(reset))
                .max()
            })
        }
        MultiAccountProviderKind::OpenAI => openai_usage_cache().try_lock().ok().and_then(|data| {
            let data = data.get(&key)?;
            [data.five_hour.as_ref(), data.seven_day.as_ref()]
                .into_iter()
                .flatten()
                .filter(|window| window.usage_ratio >= 0.99)
                .filter_map(|window| to_deadline(window.resets_at.as_deref()))
                .max()
        }),
    };
    Some(reset.unwrap_or_else(|| now + super::CACHE_DURATION.as_millis() as u64))
}
