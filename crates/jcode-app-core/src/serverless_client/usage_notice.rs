//! Human-readable serverless session-hour exhaustion notices.

/// Recognize the gateway's structured quota response without mistaking unrelated
/// HTTP failures (or successful responses) for an exhausted monthly allowance.
pub(super) fn from_response(status: reqwest::StatusCode, body: &str) -> Option<String> {
    if status.is_success() {
        return None;
    }
    let Ok(response) = serde_json::from_str::<serde_json::Value>(body) else {
        return None;
    };
    if response.get("code")?.as_str()? != "serverless_hours_exhausted" {
        return None;
    }

    let mut notice = "Your monthly serverless session-hours allowance is exhausted.".to_string();
    let seconds = |key: &str| {
        response
            .get(key)
            .and_then(serde_json::Value::as_f64)
            .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
    };
    if let (Some(used), Some(limit)) = (seconds("used_seconds"), seconds("limit_seconds")) {
        notice.push_str(&format!(
            " Used {:.2} of {:.2} serverless session hours this month.",
            used / 3600.0,
            limit / 3600.0
        ));
    }
    if let Some(reset) = response
        .get("reset_at_unix_s")
        .and_then(serde_json::Value::as_i64)
        .filter(|timestamp| *timestamp >= 0)
        .and_then(|timestamp| chrono::DateTime::from_timestamp(timestamp, 0))
    {
        notice.push_str(&format!(
            " Allowance resets at {} UTC.",
            reset.format("%Y-%m-%d %H:%M:%S")
        ));
    } else {
        notice.push_str(" Allowance resets next calendar month.");
    }
    notice.push_str(" Local sessions remain unrestricted. Continue locally with --no-serverless.");
    Some(notice)
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::StatusCode;

    fn exhausted(upgrade_url: &str) -> String {
        serde_json::json!({
            "code": "serverless_hours_exhausted",
            "used_seconds": 180000.0,
            "limit_seconds": 180000.0,
            "remaining_seconds": 0.0,
            "reset_at_unix_s": 1798761600_u64,
            "upgrade_url": upgrade_url,
        })
        .to_string()
    }

    #[test]
    fn monthly_exhaustion_explains_reset_and_unrestricted_local_sessions() {
        let notice = from_response(
            StatusCode::TOO_MANY_REQUESTS,
            &exhausted("https://billing.example.invalid/pricing"),
        )
        .unwrap();
        assert!(notice.contains("monthly serverless session-hours allowance is exhausted"));
        assert!(notice.contains("50.00 of 50.00 serverless session hours"));
        assert!(notice.contains("2027-01-01 00:00:00 UTC"));
        assert!(!notice.contains("Upgrade:"));
        assert!(notice.contains("Local sessions remain unrestricted"));
        assert!(notice.contains("--no-serverless"));
        assert!(!notice.contains("token"));
    }

    #[test]
    fn unrelated_or_successful_responses_are_not_quota_notices() {
        for body in ["not json", "{}", r#"{"code":"other_error"}"#] {
            assert!(from_response(StatusCode::TOO_MANY_REQUESTS, body).is_none());
        }
        assert!(
            from_response(
                StatusCode::OK,
                &exhausted("https://billing.example.invalid/pricing")
            )
            .is_none()
        );
    }

    #[test]
    fn nonlocal_upgrade_links_are_not_echoed() {
        let notice = from_response(
            StatusCode::PAYMENT_REQUIRED,
            &exhausted("https://billing.example.invalid/pricing"),
        )
        .unwrap();
        assert!(!notice.contains("billing.example.invalid"));
    }

    #[test]
    fn malformed_optional_fields_still_explain_exhaustion_safely() {
        let body = serde_json::json!({
            "code": "serverless_hours_exhausted",
            "used_seconds": -1,
            "limit_seconds": "invalid",
            "reset_at_unix_s": u64::MAX,
        })
        .to_string();
        let notice = from_response(StatusCode::FORBIDDEN, &body).unwrap();
        assert!(notice.contains("next calendar month"));
        assert!(!notice.contains("Used"));
        assert!(!notice.contains("Upgrade:"));
        assert!(notice.contains("--no-serverless"));
    }
}
