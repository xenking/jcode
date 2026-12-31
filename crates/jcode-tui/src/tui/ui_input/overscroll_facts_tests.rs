use super::*;

#[test]
fn overscroll_merges_cloud_machine_with_dir_and_fits_narrow() {
    let text =
        |spans: &[Span<'static>]| spans.iter().map(|s| s.content.as_ref()).collect::<String>();
    let facts = OverscrollFacts {
        machine: Some("jcode-cloud".into()),
        dir: Some("~/jcode".into()),
        branch: None,
        git: None,
        context: None,
        cost: None,
        cache: None,
        account_remaining: None,
        account_windows: None,
        auth: None,
        provider: None,
        model: Some("Opus".into()),
        effort: None,
    };
    let (wide, _) = overscroll_fit_facts(&facts, 80);
    assert_eq!(text(&wide), "☁ jcode-cloud:~/jcode Opus");
    let (narrow, fit) = overscroll_fit_facts(&facts, 14);
    assert!(fit);
    assert_eq!(text(&narrow), "☁ ~/jcode Opus");
    let (tiny, _) = overscroll_fit_facts(&facts, 12);
    assert_eq!(text(&tiny), "☁ jcode Opus");
    let local = OverscrollFacts {
        machine: None,
        ..facts
    };
    let (spans, _) = overscroll_fit_facts(&local, 80);
    assert!(!text(&spans).contains('☁'));
}
#[test]
fn overscroll_context_shows_small_bar_and_counts_and_compacts_when_narrow() {
    let facts = OverscrollFacts {
        machine: None,
        dir: Some("~/jcode".into()),
        branch: None,
        git: None,
        context: Some((74_000, 256_000)),
        cost: None,
        cache: None,
        account_remaining: None,
        account_windows: None,
        auth: None,
        provider: None,
        model: Some("Opus".into()),
        effort: None,
    };
    for width in [20, 40, 200] {
        let (spans, fits) = overscroll_fit_facts(&facts, width);
        let text: String = spans.iter().map(|span| span.content.as_ref()).collect();
        assert!(fits, "{width}: {text}");
        assert!(text.contains("29%"), "{width}: {text}");
        assert!(text.contains("󰍛 29%"), "{width}: {text}");
        assert!(!text.contains("74k") && !text.contains('▰') && !text.contains('▱'));
    }
    for (used, limit, expected, color) in [
        (0, 0, "0%", rgb(140, 140, 150)),
        (50, 100, "50%", rgb(255, 200, 100)),
        (80, 100, "80%", rgb(255, 100, 100)),
        (200, 100, "100%", rgb(255, 100, 100)),
    ] {
        let span = overscroll_context_percentage(used, limit);
        assert_eq!(span.content, expected);
        assert_eq!(span.style.fg, Some(color));
    }
}

#[test]
fn overscroll_context_uses_the_shared_usage_palette() {
    for used in [0, 49, 50, 79, 80, 100] {
        let span = overscroll_context_percentage(used, 100);
        assert_eq!(
            span.style.fg,
            Some(overscroll_usage_color(used as u8)),
            "{used}% used"
        );
    }
}

#[test]
fn overscroll_cost_distinguishes_free_estimated_and_incomplete_usage() {
    use crate::tui::info_widget::{AuthMethod, InfoWidgetData, UsageInfo, UsageProvider};

    for (available, tokens_partial, total_cost, estimated_output_cost, expected) in [
        (true, false, 0.0, 0.0, "$0.0000 est."),
        (true, false, 0.00001, 0.0, "<$0.0001 est."),
        (true, false, 1.25, 0.0, "$1.2500 est."),
        (true, false, 1.25, 0.5, "~$1.7500 est."),
        (false, false, 0.0, 0.0, "price unknown"),
        (false, false, 1.25, 0.5, "price unknown"),
        (false, true, 1.25, 0.5, "partial tokens"),
        (true, true, 1.25, 0.0, "partial tokens"),
        (true, false, -1.0, 0.0, "price unknown"),
        (true, false, f32::NAN, 0.0, "price unknown"),
        (true, false, 1.25, f32::INFINITY, "price unknown"),
    ] {
        let data = InfoWidgetData {
            provider_name: Some("模型".into()),
            auth_method: AuthMethod::ApiKey,
            usage_info: Some(UsageInfo {
                provider: UsageProvider::CostBased,
                input_tokens: 123,
                output_tokens: 45,
                available,
                tokens_partial,
                total_cost,
                estimated_output_cost,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(overscroll_cost(&data).as_deref(), Some(expected));
        assert!(
            preview_overscroll_line(&data, 80)
                .to_string()
                .contains(expected)
        );
        for width in 0..=40 {
            let line = preview_overscroll_line(&data, width);
            assert!(line.width() <= usize::from(width), "width={width}: {line}");
            let text = line.to_string();
            // A narrow line may drop the cost, but never its estimate marker alone.
            if text.contains('$') {
                assert!(expected.contains('$') && text.contains(expected), "{text}");
            }
        }
    }
}

#[test]
fn overscroll_window_labels_show_reported_usage_without_inventing_windows() {
    use crate::tui::info_widget::{AuthMethod, InfoWidgetData, UsageInfo, UsageProvider};
    let data = InfoWidgetData {
        auth_method: AuthMethod::OpenAIOAuth,
        provider_name: Some("openai".into()),
        model: Some("gpt-test".into()),
        usage_info: Some(UsageInfo {
            provider: UsageProvider::OpenAI,
            available: true,
            primary_limit_label: Some("7-day".into()),
            five_hour: 0.94,
            ..Default::default()
        }),
        ..Default::default()
    };
    let expected = format!("\u{ec81} {}", overscroll_usage_percentage(94));
    assert_eq!(overscroll_usage_windows(&data), Some(expected.clone()));
    let line = preview_overscroll_line(&data, 160);
    let text: String = line
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    assert!(text.contains(&expected), "{text}");
    let line = preview_overscroll_line(&data, 16);
    let text: String = line
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    assert!(text.contains(&expected), "{text}");
}

#[test]
fn overscroll_account_remaining_uses_available_matching_subscription_limits() {
    use crate::tui::info_widget::{AuthMethod, InfoWidgetData, UsageInfo, UsageProvider};
    let mut data = InfoWidgetData::default();
    assert_eq!(overscroll_account_remaining(&data), None);
    data.auth_method = AuthMethod::OpenAIOAuth;
    data.usage_info = Some(UsageInfo {
        provider: UsageProvider::OpenAI,
        available: true,
        five_hour: 0.25,
        seven_day: 0.60,
        ..Default::default()
    });
    assert_eq!(overscroll_account_remaining(&data), Some(40));
    data.usage_info.as_mut().unwrap().spark = Some(0.8);
    assert_eq!(overscroll_account_remaining(&data), Some(20));
    data.usage_info.as_mut().unwrap().available = false;
    assert_eq!(overscroll_account_remaining(&data), None);
    data.usage_info.as_mut().unwrap().limit_reached = true;
    assert_eq!(overscroll_account_remaining(&data), Some(0));
    data.auth_method = AuthMethod::OpenAIApiKey;
    assert_eq!(overscroll_account_remaining(&data), None);
    data.auth_method = AuthMethod::AnthropicOAuth;
    assert_eq!(overscroll_account_remaining(&data), None);
    let info = data.usage_info.as_mut().unwrap();
    info.provider = UsageProvider::Anthropic;
    info.available = true;
    info.limit_reached = false;
    info.spark = None;
    assert_eq!(overscroll_account_remaining(&data), Some(40));
    data.usage_info.as_mut().unwrap().five_hour = f32::NAN;
    assert_eq!(overscroll_account_remaining(&data), None);
}

#[test]
fn overscroll_context_formats_small_and_large_token_counts() {
    for (tokens, expected) in [
        (0, "0"),
        (999, "999"),
        (1_234, "1.2k"),
        (74_000, "74k"),
        (256_000, "256k"),
        (1_000_000, "1.0M"),
    ] {
        assert_eq!(overscroll_format_tokens(tokens), expected);
    }
}
