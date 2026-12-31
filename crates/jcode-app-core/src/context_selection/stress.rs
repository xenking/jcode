use super::{Duration, ScoringSettings, score};

#[test]
fn context_selection_stress_rejects_invalid_work_before_admission() {
    let mut settings = ScoringSettings::from_environment();
    settings.directory = Some("/".into());
    settings.timeout = Duration::from_secs(1);
    let oversized = "x".repeat(512 * 1024 + 1);
    for (items, question, expected) in [
        ([""], "Where is the log?", "invalid_input"),
        (["The log rotated."], "  ", "invalid_input"),
        ([oversized.as_str()], "Where is the log?", "source_limit"),
    ] {
        assert_eq!(
            score(
                &settings,
                "",
                &items,
                question,
                &|| false,
                &super::QueueTime::default()
            )
            .unwrap_err(),
            expected
        );
    }
}

#[cfg(feature = "context-scorer")]
mod native {
    use super::super::{Instant, Scores};
    use super::*;
    use serde_json::{Value, json};
    use std::sync::{
        Barrier,
        atomic::{AtomicUsize, Ordering},
    };
    use std::thread;

    const REPEATS: usize = 5;
    const WIDTHS: [usize; 3] = [1, 4, 8];
    const ADMISSION_LIMIT: usize = 4;
    const SCORE_TOLERANCE: f32 = 1e-5;
    const SUBJECTS: [(&str, &str, &str); 8] = [
        (
            "database",
            "Why was the PostgreSQL index invalid?",
            "The migration dropped the old PostgreSQL index concurrently. A failed unique build left an invalid entry until the next deployment.",
        ),
        (
            "transport",
            "Where did the delayed train terminate?",
            "The overnight train passed through the mountain tunnel but terminated in Bern after ice stopped traffic north of the city.",
        ),
        (
            "gardening",
            "What damaged the roots of the tomatoes?",
            "The tomato roots rotted when the irrigation valve stayed open through the weekend and left the garden beds saturated.",
        ),
        (
            "packaging",
            "Which package was shipped without a signature?",
            "The nightly package for the tablet left the mirror without a signature because the release key was offline during the build.",
        ),
        (
            "cooking",
            "When should the sourdough be folded?",
            "Fold the sourdough three times at half-hour intervals before leaving the dough to finish its first rise on the counter.",
        ),
        (
            "astronomy",
            "What obscured the view of Saturn?",
            "Clouds obscured Saturn shortly after dusk, so the observatory postponed the telescope demonstration until the following evening.",
        ),
        (
            "buildings",
            "Which floor contained the leaking radiator?",
            "The radiator on the fourth floor leaked into an electrical closet, and the building manager shut off that heating loop.",
        ),
        (
            "inventory",
            "Why did the spare battery go missing?",
            "The spare battery was loaned to a survey crew at dawn, but their handoff never appeared in the inventory ledger.",
        ),
    ];

    struct Observation {
        elapsed: Duration,
        answer: Result<Scores, &'static str>,
    }

    fn call(
        settings: &ScoringSettings,
        case: usize,
        stopped: &(dyn Fn() -> bool + Sync),
    ) -> Observation {
        let (context, question, _) = SUBJECTS[case];
        let items: [_; SUBJECTS.len()] =
            std::array::from_fn(|i| SUBJECTS[(2 * case + i) % SUBJECTS.len()].2);
        let start = Instant::now();
        let answer = score(
            settings,
            context,
            &items,
            question,
            stopped,
            &crate::context_selection::QueueTime::default(),
        );
        Observation {
            elapsed: start.elapsed(),
            answer,
        }
    }

    fn checked_scores(scores: &Scores) -> &[f32] {
        assert_eq!(scores.scores.len(), SUBJECTS.len());
        assert!(scores.windows > 0 && scores.tokens > 0 && scores.evaluate_ns > 0);
        assert!(!scores.question_trimmed);
        &scores.scores
    }

    fn max_delta(left: &[f32], right: &[f32]) -> f32 {
        assert_eq!(left.len(), right.len());
        left.iter()
            .zip(right)
            .map(|(l, r)| (l - r).abs())
            .fold(0.0, f32::max)
    }

    fn check_warm(scores: &Scores, expected: &[f32]) {
        let delta = max_delta(checked_scores(scores), expected);
        assert!(delta <= SCORE_TOLERANCE, "score drift {delta}");
        assert_eq!(scores.load_ms, 0, "unexpected model reload");
    }

    fn burst(settings: &ScoringSettings, width: usize, offset: usize) -> Vec<(usize, Observation)> {
        let barrier = Barrier::new(width + 1);
        thread::scope(|scope| {
            let calls = (0..width)
                .map(|index| {
                    let barrier = &barrier;
                    let case = (offset + index) % SUBJECTS.len();
                    scope.spawn(move || {
                        barrier.wait();
                        (case, call(settings, case, &|| false))
                    })
                })
                .collect::<Vec<_>>();
            barrier.wait();
            calls.into_iter().map(|join| join.join().unwrap()).collect()
        })
    }

    fn millis(elapsed: Duration) -> f64 {
        elapsed.as_secs_f64() * 1000.0
    }

    fn latency(mut samples: Vec<Duration>) -> Value {
        if samples.is_empty() {
            return Value::Null;
        }
        samples.sort_unstable();
        let percentile = |pct: usize| millis(samples[(samples.len() * pct).div_ceil(100) - 1]);
        json!({"n": samples.len(), "p50": percentile(50), "p95": percentile(95),
            "p99": percentile(99), "max": millis(*samples.last().unwrap())})
    }

    fn measure(settings: &ScoringSettings, serial: &[Vec<f32>], width: usize) -> Value {
        let mut all = Vec::new();
        let mut succeeded = Vec::new();
        let mut rejected = Vec::new();
        let mut queue_full_by_repeat = Vec::new();
        let mut max_admitted = 0;
        for repeat in 0..REPEATS {
            let mut admitted = 0;
            for (case, observation) in burst(settings, width, repeat) {
                all.push(observation.elapsed);
                match observation.answer {
                    Ok(scores) => {
                        check_warm(&scores, &serial[case]);
                        succeeded.push(observation.elapsed);
                        admitted += 1;
                    }
                    Err("queue_full") => rejected.push(observation.elapsed),
                    Err(reason) => panic!("width {width}, repeat {repeat}, case {case}: {reason}"),
                }
            }
            assert!(
                (width.min(ADMISSION_LIMIT - 1)..=width.min(ADMISSION_LIMIT)).contains(&admitted),
                "width {width}, repeat {repeat}: admitted {admitted}"
            );
            max_admitted = max_admitted.max(admitted);
            queue_full_by_repeat.push(width - admitted);
        }
        json!({"width": width, "max_admitted": max_admitted, "queue_full": rejected.len(),
            "queue_full_by_repeat": queue_full_by_repeat, "all_ms": latency(all),
            "success_ms": latency(succeeded), "queue_full_ms": latency(rejected)})
    }

    #[test]
    #[ignore = "requires a local JCODE_CONTEXT_SCORER_DIR and a supported device"]
    fn context_selection_stress_native() {
        let settings = ScoringSettings::from_environment();
        assert!(
            settings.directory.is_some(),
            "set JCODE_CONTEXT_SCORER_DIR to an absolute checkpoint directory"
        );
        assert!(
            matches!(settings.device, "cpu" | "metal"),
            "set a supported JCODE_CONTEXT_SCORER_DEVICE"
        );

        let cold = call(&settings, 0, &|| false);
        let cold_scores = cold.answer.expect("cold request failed");
        assert!(
            cold_scores.load_ms > 0,
            "run the cold request in a fresh process"
        );
        let mut warmup_ms = Vec::new();
        let serial = (0..SUBJECTS.len())
            .map(|case| {
                let observation = call(&settings, case, &|| false);
                warmup_ms.push(observation.elapsed);
                let warm = observation.answer.expect("serial warmup failed");
                assert_eq!(warm.load_ms, 0);
                checked_scores(&warm).to_vec()
            })
            .collect::<Vec<_>>();
        assert!(max_delta(checked_scores(&cold_scores), &serial[0]) <= SCORE_TOLERANCE);
        for (case, scores) in serial.iter().enumerate() {
            for other in &serial[..case] {
                assert!(
                    max_delta(scores, other) > 2.0 * SCORE_TOLERANCE,
                    "serial baselines for case {case} are indistinguishable"
                );
            }
        }
        let bursts = WIDTHS.map(|width| measure(&settings, &serial, width));

        let mut deadline_settings = settings.clone();
        deadline_settings.timeout = Duration::from_millis(5);
        let deadline = call(&deadline_settings, 7, &|| false);
        assert_eq!(deadline.answer.unwrap_err(), "timeout");
        assert!(deadline.elapsed >= deadline_settings.timeout);
        assert!(deadline.elapsed < Duration::from_millis(500));
        let after_deadline = call(&settings, 2, &|| false);
        check_warm(
            &after_deadline.answer.expect("request after timeout failed"),
            &serial[2],
        );

        let polls = AtomicUsize::new(0);
        // The fourth stop check is the first response poll, after the request handoff.
        let cancellation = call(&settings, 5, &|| polls.fetch_add(1, Ordering::Relaxed) >= 3);
        assert_eq!(cancellation.answer.unwrap_err(), "cancelled");
        assert_eq!(polls.load(Ordering::Relaxed), 4);
        assert!(cancellation.elapsed < Duration::from_millis(500));
        let after_cancellation = call(&settings, 4, &|| false);
        check_warm(
            &after_cancellation
                .answer
                .expect("request after cancellation failed"),
            &serial[4],
        );

        println!(
            "STRESS_NATIVE {}",
            json!({"device": settings.device, "repeats": REPEATS,
            "cold_ms": millis(cold.elapsed), "cold_load_ms": cold_scores.load_ms,
            "warmup_ms": latency(warmup_ms), "bursts": bursts, "deadline_budget_ms": millis(deadline_settings.timeout),
            "deadline_ms": millis(deadline.elapsed), "after_deadline_ms": millis(after_deadline.elapsed),
            "cancellation_ms": millis(cancellation.elapsed),
            "after_cancellation_ms": millis(after_cancellation.elapsed)})
        );
    }
}
