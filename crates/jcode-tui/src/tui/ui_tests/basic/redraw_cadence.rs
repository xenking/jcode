// Redraw-cadence policy: which app states justify repainting at animation
// speed, and which must not.
//
// This exists because of a real, user-visible bug: a transient status notice
// (e.g. "Swarm plan synced ...") put the whole client on the animation cadence.
// At 60fps that is ~180 full frames per notice, each re-deriving the transcript,
// header, status line, and composer into essentially identical cells. Keystrokes
// landed behind one of those frames, so a freshly spawned session felt laggy,
// and a notice that kept re-arming held the client there indefinitely.
//
// `scripts/repro_input_lag.py --live` measures the same thing end to end against
// a real binary; these tests are the cheap gate that runs in CI.

/// A state whose only "live" element is a piece of static text chrome.
fn static_chrome_state(notice: Option<&str>) -> TestState {
    TestState {
        display_messages: vec![DisplayMessage {
            role: "user".to_string(),
            content: "a real prompt".to_string(),
            tool_calls: vec![],
            duration_secs: None,
            title: None,
            tool_data: None,
            codemode: None,
            ask: None,
        }],
        status_notice: notice.map(str::to_string),
        status: ProcessingStatus::Idle,
        time_since_activity: Some(Duration::from_secs(1)),
        ..Default::default()
    }
}

fn full_tier_policy() -> crate::perf::TuiPerfPolicy {
    // Build from the real policy so a new field cannot silently drift, then pin
    // the parts these assertions depend on. The host's load average must not
    // decide whether this test passes.
    crate::perf::TuiPerfPolicy {
        tier: crate::perf::PerformanceTier::Full,
        enable_decorative_animations: true,
        animation_fps: 60,
        redraw_fps: 60,
        ..crate::perf::tui_policy()
    }
}

/// The regression gate: a status notice must not pull the redraw loop to
/// animation cadence.
#[test]
fn a_status_notice_does_not_force_animation_cadence() {
    let policy = full_tier_policy();
    let animation_interval = Duration::from_millis(1000 / u64::from(policy.animation_fps.max(1)));

    let quiet = crate::tui::redraw_interval_with_policy(&static_chrome_state(None), &policy);
    let with_notice = crate::tui::redraw_interval_with_policy(
        &static_chrome_state(Some("Swarm plan synced (v55, 98 items)")),
        &policy,
    );

    assert!(
        with_notice > animation_interval,
        "a static notice must not repaint at animation cadence \
         (got {with_notice:?}, animation is {animation_interval:?})"
    );
    assert!(
        with_notice <= Duration::from_millis(250),
        "the notice still has to retire promptly (got {with_notice:?})"
    );
    // A notice may legitimately tick a little faster than deep idle, but it must
    // not be dramatically more expensive than the same screen without it.
    assert!(
        with_notice >= quiet / 4,
        "a notice must not cost many times the quiet cadence \
         (notice {with_notice:?} vs quiet {quiet:?})"
    );
}

/// The fix must not slow down states that genuinely animate: streaming output
/// still needs the fast cadence even though a notice may be on screen too.
#[test]
fn streaming_output_keeps_the_fast_cadence_even_with_a_notice() {
    let policy = full_tier_policy();
    let fast_interval = Duration::from_millis(1000 / u64::from(policy.redraw_fps.max(1)));

    let mut state = static_chrome_state(Some("Swarm plan synced"));
    state.streaming_text = "partial assistant answer".to_string();

    assert_eq!(
        crate::tui::redraw_interval_with_policy(&state, &policy),
        fast_interval,
        "streaming must still repaint at the fast cadence"
    );
}

/// `periodic_redraw_required` decides whether a tick draws at all. A notice must
/// still get frames (otherwise it would never appear or retire); the fix is
/// about cadence, not about dropping the notice.
#[test]
fn a_status_notice_still_requires_periodic_frames() {
    assert!(
        crate::tui::periodic_redraw_required(&static_chrome_state(Some("Swarm plan synced"))),
        "a visible notice must still be repainted so it can appear and expire"
    );
}

/// A fresh empty session shows the decorative donut and legitimately animates,
/// not at the idle cadence; there is no input to be responsive about yet.
///
/// The exact rate is the decoration's own capped cadence rather than the full
/// configured `animation_fps`: measured on a real session, 60fps cost 0.224 CPU
/// cores versus 0.104 at 30fps for motion a terminal cannot render any smoother.
/// The cap itself is pinned by
/// `the_decorative_animation_is_capped_below_the_configured_animation_rate`;
/// here we only require that the donut still animates.
#[test]
fn an_idle_empty_session_still_animates_smoothly() {
    let _idle_animation = IdleAnimationEnvGuard::enable();
    crate::perf::pin_full_profile_for_tests();
    let policy = full_tier_policy();
    let idle = TestState {
        time_since_activity: Some(Duration::from_millis(200)),
        ..Default::default()
    };
    let interval = crate::tui::redraw_interval_with_policy(&idle, &policy);
    assert!(
        interval < crate::tui::REDRAW_IDLE,
        "an empty idle screen should animate faster than the idle cadence (got {interval:?})"
    );
    assert!(
        interval <= Duration::from_millis(40),
        "the donut must still read as motion (got {interval:?})"
    );
}

/// While the user is actively typing, the decoration must step aside so
/// keystrokes are not queued behind a 60fps animation frame.
#[test]
fn active_typing_backs_the_decorative_animation_off() {
    let policy = full_tier_policy();
    let fast = Duration::from_millis(1000 / u64::from(policy.animation_fps.max(1)));
    let typing = TestState {
        input: "hel".to_string(),
        cursor_pos: 3,
        time_since_user_interaction: Some(Duration::from_millis(30)),
        ..Default::default()
    };
    let interval = crate::tui::redraw_interval_with_policy(&typing, &policy);
    assert!(
        interval > fast,
        "typing must not compete with animation frames (got {interval:?})"
    );
}

/// A draft left sitting in the composer must not permanently downgrade the
/// animation: the backoff is about active typing, not about having text.
#[test]
fn a_paused_draft_lets_the_animation_recover() {
    let _idle_animation = IdleAnimationEnvGuard::enable();
    crate::perf::pin_full_profile_for_tests();
    let policy = full_tier_policy();
    let paused = TestState {
        input: "a draft i walked away from".to_string(),
        cursor_pos: 5,
        time_since_user_interaction: Some(Duration::from_secs(3)),
        ..Default::default()
    };
    let interval = crate::tui::redraw_interval_with_policy(&paused, &policy);
    assert!(
        interval < crate::tui::REDRAW_IDLE && interval <= Duration::from_millis(40),
        "the animation must recover once typing stops (got {interval:?})"
    );
}

/// The decorative idle animation must be capped below the configured animation
/// rate, because its cost is linear in frame rate while its perceived smoothness
/// is not.
///
/// Measured on a real session with `scripts/sweep_animation_fps.py`: 60fps costs
/// 0.224 CPU cores over an idle baseline, 30fps costs 0.104, and keystroke
/// latency is identical at both. Spending a fifth of a core to animate a
/// decoration is the difference the user felt as "spawning a new one still lags".
#[test]
fn the_decorative_animation_is_capped_below_the_configured_animation_rate() {
    let _idle_animation = IdleAnimationEnvGuard::enable();
    crate::perf::pin_full_profile_for_tests();
    let policy = full_tier_policy();
    assert_eq!(
        policy.animation_fps, 60,
        "this test assumes the 60fps default it is protecting against"
    );
    let configured = Duration::from_millis(1000 / u64::from(policy.animation_fps));

    let idle = TestState {
        time_since_activity: Some(Duration::from_millis(200)),
        ..Default::default()
    };
    let interval = crate::tui::redraw_interval_with_policy(&idle, &policy);
    assert!(
        interval > configured,
        "the decoration must not run at the full configured rate (got {interval:?})"
    );
    assert!(
        interval <= Duration::from_millis(40),
        "the decoration must still look like motion (got {interval:?})"
    );
}

/// A user who configures a *lower* animation rate must keep it: the cap is a
/// ceiling, not an override.
#[test]
fn a_lower_configured_animation_rate_is_respected() {
    let _idle_animation = IdleAnimationEnvGuard::enable();
    crate::perf::pin_full_profile_for_tests();
    let mut policy = full_tier_policy();
    policy.animation_fps = 10;
    let idle = TestState {
        time_since_activity: Some(Duration::from_millis(200)),
        ..Default::default()
    };
    assert_eq!(
        crate::tui::redraw_interval_with_policy(&idle, &policy),
        Duration::from_millis(100),
        "a configured 10fps must not be raised by the decorative cap"
    );
}

/// The post-onboarding notice screen: the transcript holds only system
/// notices ("Here are a few things you can try", the login summary), the user
/// pressed a key moments ago, and no stream has ever run in this process.
///
/// `time_since_activity()` reports "past the deep-idle threshold" for any
/// non-empty never-streamed transcript, which is meant for *restored dormant*
/// sessions. Treating this screen as dormant parked the donut and the redraw
/// loop at the 5s crawl the instant onboarding finished, so the decorative
/// animation never ran on the exact screen it was designed for. A recent
/// keystroke is proof the session is not dormant.
fn just_touched_notice_screen() -> TestState {
    TestState {
        display_messages: vec![DisplayMessage {
            role: "system".to_string(),
            content: "Here are a few things you can try: ...".to_string(),
            tool_calls: vec![],
            duration_secs: None,
            title: None,
            tool_data: None,
            codemode: None,
            ask: None,
        }],
        status: ProcessingStatus::Idle,
        // What `time_since_activity()` actually reports for a non-empty
        // transcript that has never streamed: already past deep idle.
        time_since_activity: Some(crate::tui::REDRAW_DEEP_IDLE_AFTER + Duration::from_secs(1)),
        // The user pressed a key two seconds ago (long enough that the
        // typing backoff has expired, far from dormant).
        time_since_user_interaction: Some(Duration::from_secs(2)),
        ..Default::default()
    }
}

#[test]
fn a_recent_keystroke_keeps_the_notice_screen_out_of_deep_idle() {
    let _idle_animation = IdleAnimationEnvGuard::enable();
    crate::perf::pin_full_profile_for_tests();
    let policy = full_tier_policy();

    let state = just_touched_notice_screen();
    assert!(
        crate::tui::idle_donut_active(&state),
        "a notice-only screen the user just touched wants the donut"
    );
    let interval = crate::tui::redraw_interval_with_policy(&state, &policy);
    assert!(
        interval < crate::tui::REDRAW_IDLE && interval <= Duration::from_millis(40),
        "the animation must actually be paced, not parked at deep idle (got {interval:?})"
    );
}

/// The flip side: once the user walks away for the deep-idle window, the same
/// screen must still fall back to the crawl. The fix is about *recent*
/// interaction, not about disabling deep idle for notice screens.
#[test]
fn a_notice_screen_left_alone_still_reaches_deep_idle() {
    let _idle_animation = IdleAnimationEnvGuard::enable();
    crate::perf::pin_full_profile_for_tests();
    let policy = full_tier_policy();

    let mut state = just_touched_notice_screen();
    state.time_since_user_interaction =
        Some(crate::tui::REDRAW_DEEP_IDLE_AFTER + Duration::from_secs(1));
    assert!(
        !crate::tui::idle_donut_active(&state),
        "a dormant notice screen must not keep the donut spinning"
    );
    assert_eq!(
        crate::tui::redraw_interval_with_policy(&state, &policy),
        crate::tui::REDRAW_DEEP_IDLE,
        "a dormant notice screen must tick at the deep-idle crawl"
    );
}

/// A turn that already streamed text and is now thinking or running a tool
/// shows a fully revealed transcript. Repainting it at the fast cadence redrew
/// identical cells 66 times a second on a live client (about 0.2 cores per
/// waiting session). Only the spinner and timer change, so it must drop to the
/// spinner cadence, while a pending reveal backlog keeps the fast cadence.
#[test]
fn fully_revealed_stream_waiting_on_the_turn_drops_to_spinner_cadence() {
    let policy = full_tier_policy();
    let fast_interval = Duration::from_millis(1000 / u64::from(policy.redraw_fps.max(1)));

    let mut waiting = static_chrome_state(None);
    waiting.status = ProcessingStatus::Streaming;
    waiting.streaming_text = "partial assistant answer".to_string();
    waiting.stream_reveal_pending = Some(false);
    // TestState::is_processing derives from status.
    assert_eq!(
        crate::tui::redraw_interval_with_policy(&waiting, &policy),
        crate::tui::REDRAW_STATIC_STREAM,
        "fully revealed streamed text must not repaint at the fast cadence"
    );

    let mut revealing = waiting.clone();
    revealing.stream_reveal_pending = Some(true);
    assert_eq!(
        crate::tui::redraw_interval_with_policy(&revealing, &policy),
        fast_interval,
        "a reveal backlog must keep the smooth fast cadence"
    );
}

/// Background panes stay live but must not repaint at full frame rate: a swarm
/// keeps many unfocused clients streaming at once.
#[test]
fn unfocused_streaming_client_is_capped_but_focused_is_not() {
    let policy = full_tier_policy();
    let mut state = TestState {
        status: ProcessingStatus::Streaming,
        streaming_text: "partial reply".to_string(),
        stream_reveal_pending: Some(true),
        ..Default::default()
    };
    let focused = crate::tui::redraw_interval_with_policy(&state, &policy);
    assert!(focused < crate::tui::redraw_schedule::REDRAW_UNFOCUSED_MIN);
    state.unfocused = true;
    assert_eq!(
        crate::tui::redraw_interval_with_policy(&state, &policy),
        crate::tui::redraw_schedule::REDRAW_UNFOCUSED_STREAM
    );
}

/// A background turn with nothing left to reveal (thinking, running a tool)
/// only moves a spinner, so it ticks at the 1s liveness rate. Measured live:
/// such sessions held 10 full frames/s each before.
#[test]
fn unfocused_turn_without_reveal_backlog_ticks_at_liveness_rate() {
    let policy = full_tier_policy();
    for text in ["", "already revealed reply"] {
        let state = TestState {
            status: ProcessingStatus::Streaming,
            streaming_text: text.to_string(),
            stream_reveal_pending: Some(false),
            unfocused: true,
            ..Default::default()
        };
        assert_eq!(
            crate::tui::redraw_interval_with_policy(&state, &policy),
            crate::tui::redraw_schedule::REDRAW_PASSIVE_LIVENESS,
            "text={text:?}"
        );
    }
}

#[test]
fn test_reset_available_hint_renders_and_keeps_redrawing_at_deep_idle() {
    let _lock = viewport_snapshot_test_lock();
    let mut state = TestState {
        display_messages: vec![DisplayMessage::system("seed")],
        time_since_activity: Some(crate::tui::REDRAW_DEEP_IDLE_AFTER + Duration::from_secs(1)),
        openai_reset_hint: Some(
            "2 resets available · expiry unknown (2 resets) · /reset usage limits openai",
        ),
        ..Default::default()
    };
    assert!(crate::tui::TuiState::has_notification(&state));
    assert!(crate::tui::periodic_redraw_required(&state));
    assert_ne!(
        crate::tui::redraw_interval(&state),
        crate::tui::REDRAW_DEEP_IDLE
    );

    let mut terminal = Terminal::new(TestBackend::new(80, 3)).unwrap();
    terminal
        .draw(|frame| input_ui::draw_notification(frame, &state, Rect::new(0, 1, 80, 1)))
        .unwrap();
    let buffer = terminal.backend().buffer();
    let rows: Vec<String> = (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect()
        })
        .collect();
    assert!(
        rows[1].contains(
            "2 resets available · expiry unknown (2 resets) · /reset usage limits openai"
        )
    );
    assert!(rows[0].trim().is_empty());
    assert!(rows[2].trim().is_empty());

    state.openai_reset_hint = None;
    assert!(!crate::tui::TuiState::has_notification(&state));
    assert!(!crate::tui::periodic_redraw_required(&state));
    assert_eq!(
        crate::tui::redraw_interval(&state),
        crate::tui::REDRAW_DEEP_IDLE
    );
}

#[test]
fn test_redraw_interval_uses_low_frequency_during_remote_startup_phase() {
    let _lock = viewport_snapshot_test_lock();
    clear_flicker_frame_history_for_tests();
    let idle = TestState {
        anim_elapsed: 10.0,
        display_messages: vec![DisplayMessage::system("seed".to_string())],
        time_since_activity: Some(crate::tui::REDRAW_DEEP_IDLE_AFTER + Duration::from_secs(1)),
        ..Default::default()
    };
    let startup = TestState {
        time_since_activity: idle.time_since_activity,
        remote_startup_phase_active: true,
        ..Default::default()
    };

    let idle_interval = crate::tui::redraw_interval(&idle);
    let startup_interval = crate::tui::redraw_interval(&startup);

    assert_eq!(idle_interval, crate::tui::REDRAW_DEEP_IDLE);
    assert_eq!(startup_interval, crate::tui::REDRAW_REMOTE_STARTUP);
}

#[test]
fn test_cold_cache_warning_keeps_redrawing_at_deep_idle() {
    let _lock = viewport_snapshot_test_lock();
    clear_flicker_frame_history_for_tests();
    // Regression: the notification line renders a `🧊 cache cold` warning once
    // the prompt cache TTL expires, but the cache only goes cold long after the
    // 30s deep-idle cutoff. Without a dedicated wakeup the idle loop short-
    // circuits to `false` and never repaints to reveal the warning before the
    // user submits their next prompt.
    let deep_idle = crate::tui::REDRAW_DEEP_IDLE_AFTER + Duration::from_secs(1);

    let idle = TestState {
        display_messages: vec![DisplayMessage::system("seed".to_string())],
        time_since_activity: Some(deep_idle),
        ..Default::default()
    };
    assert!(
        !crate::tui::periodic_redraw_required(&idle),
        "a quiet deep-idle session should not require periodic redraws"
    );

    let cold = TestState {
        display_messages: vec![DisplayMessage::system("seed".to_string())],
        time_since_activity: Some(deep_idle),
        cache_ttl_status: Some(crate::tui::CacheTtlInfo {
            is_estimate: false,
            remaining_secs: 0,
            ttl_secs: 300,
            is_cold: true,
            cold_for_secs: 90,
            cached_tokens: Some(4000),
        }),
        ..Default::default()
    };
    assert!(
        crate::tui::periodic_redraw_required(&cold),
        "a cold prompt cache must keep driving redraws so the warning appears at deep idle"
    );
    assert_ne!(
        crate::tui::redraw_interval(&cold),
        crate::tui::REDRAW_DEEP_IDLE,
        "a cold cache should bump the redraw interval above the deep-idle cadence"
    );

    let warm_countdown = TestState {
        display_messages: vec![DisplayMessage::system("seed".to_string())],
        time_since_activity: Some(deep_idle),
        cache_ttl_status: Some(crate::tui::CacheTtlInfo {
            is_estimate: false,
            remaining_secs: 30,
            ttl_secs: 300,
            is_cold: false,
            cold_for_secs: 0,
            cached_tokens: Some(4000),
        }),
        ..Default::default()
    };
    assert!(
        crate::tui::periodic_redraw_required(&warm_countdown),
        "the last-minute cache countdown must keep driving redraws at deep idle"
    );

    // For long TTLs the countdown window scales (10% of TTL, capped at 10min):
    // a 1h cache with 5 minutes left is about to expire and must warn.
    let warm_countdown_1h = TestState {
        display_messages: vec![DisplayMessage::system("seed".to_string())],
        time_since_activity: Some(deep_idle),
        cache_ttl_status: Some(crate::tui::CacheTtlInfo {
            is_estimate: false,
            remaining_secs: 300,
            ttl_secs: 3600,
            is_cold: false,
            cold_for_secs: 0,
            cached_tokens: Some(4000),
        }),
        ..Default::default()
    };
    assert!(
        crate::tui::periodic_redraw_required(&warm_countdown_1h),
        "a 1h cache within its scaled countdown window must keep driving redraws"
    );

    let warm = TestState {
        display_messages: vec![DisplayMessage::system("seed".to_string())],
        time_since_activity: Some(deep_idle),
        cache_ttl_status: Some(crate::tui::CacheTtlInfo {
            is_estimate: false,
            remaining_secs: 200,
            ttl_secs: 300,
            is_cold: false,
            cold_for_secs: 0,
            cached_tokens: Some(4000),
        }),
        ..Default::default()
    };
    assert!(
        !crate::tui::periodic_redraw_required(&warm),
        "a warm cache far from expiry should stay deep-idle"
    );
}

#[test]
fn test_active_swarm_spinner_keeps_redrawing_at_deep_idle() {
    let _lock = viewport_snapshot_test_lock();
    clear_flicker_frame_history_for_tests();
    fn swarm_member(status: &str) -> crate::protocol::SwarmMemberStatus {
        crate::protocol::SwarmMemberStatus {
            session_id: format!("session-{status}"),
            friendly_name: Some("worker".to_string()),
            status: status.to_string(),
            detail: None,
            task_label: None,
            role: None,
            is_headless: Some(true),
            live_attachments: None,
            status_age_secs: Some(3),
            output_tail: None,
            report_back_to_session_id: None,
            todo_progress: None,
            todo_items: Vec::new(),
            runtime: crate::protocol::SwarmMemberRuntime::default(),
        }
    }

    let deep_idle = crate::tui::REDRAW_DEEP_IDLE_AFTER + Duration::from_secs(1);

    let quiet = TestState {
        display_messages: vec![DisplayMessage::system("seed".to_string())],
        time_since_activity: Some(deep_idle),
        ..Default::default()
    };
    assert!(
        !crate::tui::periodic_redraw_required(&quiet),
        "a quiet deep-idle session should not require periodic redraws"
    );

    // Every active status must keep the spinner animating.
    for status in ["running", "streaming", "thinking"] {
        let animating = TestState {
            display_messages: vec![DisplayMessage::system("seed".to_string())],
            time_since_activity: Some(deep_idle),
            swarm_members: vec![swarm_member(status)],
            ..Default::default()
        };
        assert!(
            crate::tui::periodic_redraw_required(&animating),
            "an {status} swarm agent must keep driving redraws at deep idle"
        );
        // Pinned to the Full tier: the Minimal tier (picked from the host's
        // load, SSH or WSL) deliberately slows this to the liveness rate.
        assert_eq!(
            crate::tui::redraw_interval_with_policy(&animating, &full_tier_policy()),
            crate::tui::REDRAW_SWARM_SPINNER,
            "an {status} swarm agent should repaint at the spinner cadence"
        );
    }

    // Terminal statuses render fixed glyphs: no animation frames needed, the
    // deep-idle short-circuit must stay in effect.
    for status in ["completed", "failed", "stopped", "ready", "blocked"] {
        let settled = TestState {
            display_messages: vec![DisplayMessage::system("seed".to_string())],
            time_since_activity: Some(deep_idle),
            swarm_members: vec![swarm_member(status)],
            ..Default::default()
        };
        assert!(
            !crate::tui::periodic_redraw_required(&settled),
            "a {status} swarm agent renders a static glyph and should stay deep-idle"
        );
        assert_eq!(
            crate::tui::redraw_interval(&settled),
            crate::tui::REDRAW_DEEP_IDLE,
            "a {status} swarm agent should not bump the redraw cadence"
        );
    }
}
