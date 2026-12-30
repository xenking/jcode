use std::{cell::Cell, path::PathBuf};

use serde::Deserialize;

use super::*;

const FIXTURES: &str = include_str!("../../../scripts/native_context/reference/inputs.json");
const GOLDEN: &str = include_str!("../../../scripts/native_context/reference/golden.json");

#[derive(Deserialize)]
struct Cases<T> {
    cases: Vec<T>,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    context: String,
    items: Vec<String>,
    goals: Vec<String>,
    top_k: usize,
    budget_bytes: usize,
    window_tokens: Option<usize>,
}

#[derive(Deserialize)]
struct Golden {
    name: String,
    tokenization: Tokenization,
    windows: Vec<Vec<usize>>,
    results: Vec<Ranked>,
}

#[derive(Deserialize)]
struct Tokenization {
    context: Encoded,
    items: Vec<Encoded>,
    questions: Vec<Encoded>,
}

#[derive(Deserialize)]
struct Encoded {
    ids: Vec<u32>,
    offsets: Vec<(usize, usize)>,
}

#[derive(Deserialize)]
struct Ranked {
    scores: Vec<f32>,
    top_k: Vec<usize>,
    kept: Vec<usize>,
    text: String,
}

const SCORE_TOLERANCE: (f32, f32) = (0.002, 0.0005);

#[test]
#[ignore = "requires pinned offline Qwen3-1.7B-Base weights"]
fn cpu_matches_reference() {
    verify_model(Device::Cpu, false);
}

#[test]
#[cfg(all(feature = "metal", target_os = "macos"))]
#[ignore = "requires pinned offline Qwen3-1.7B-Base weights and Metal"]
fn metal_matches_reference() {
    verify_model(Device::Metal, false);
}

#[test]
#[cfg(all(feature = "metal", target_os = "macos"))]
#[ignore = "requires pinned offline Qwen3-1.7B-Base weights and Metal"]
fn metal_mixed_matches_reference() {
    verify_model(Device::Metal, true);
}

fn verify_model(device: Device, mixed: bool) {
    let path =
        PathBuf::from(jcode_env::var_os("JCODE_SCORER_MODEL").expect("set JCODE_SCORER_MODEL"));
    let start = Instant::now();
    let model = if mixed {
        Model::load_metal_mixed_precision(&path)
    } else {
        Model::load(&path, device)
    }
    .expect("pinned local model loads");
    println!("{device:?} model load {:?}", start.elapsed());
    let fixture: Cases<Case> = serde_json::from_str(FIXTURES).unwrap();
    let golden: Cases<Golden> = serde_json::from_str(GOLDEN).unwrap();
    assert_eq!(fixture.cases.len(), golden.cases.len());
    let mut cached_errors = Vec::new();
    let mut fresh_errors = Vec::new();
    let mut carry_errors = Vec::new();
    for (input, expected) in fixture.cases.iter().zip(&golden.cases) {
        assert_eq!(input.name, expected.name);
        let items: Vec<_> = input.items.iter().map(String::as_str).collect();
        let questions: Vec<_> = input.goals.iter().map(String::as_str).collect();
        let check = || Ok(());
        let request = Request::new(
            &model.tokenizer,
            &input.context,
            &items,
            &questions,
            Mode::Reference(input.window_tokens.unwrap_or(8000)),
            &check,
        )
        .unwrap();
        compare_tokens(&request.context, &expected.tokenization.context);
        assert_eq!(request.items.len(), expected.tokenization.items.len());
        for (actual, expected) in request.items.iter().zip(&expected.tokenization.items) {
            compare_tokens(actual, expected);
        }
        assert_eq!(
            request.questions.len(),
            expected.tokenization.questions.len()
        );
        for (actual, expected) in request
            .questions
            .iter()
            .zip(&expected.tokenization.questions)
        {
            compare_tokens(actual, expected);
        }
        let windows: Vec<Vec<usize>> = request
            .windows
            .iter()
            .map(|window| {
                request
                    .segments(window)
                    .iter()
                    .map(|segment| segment.item)
                    .collect()
            })
            .collect();
        assert_eq!(windows, expected.windows);

        let cached = model
            .evaluate(&request, true, Duration::ZERO, &check)
            .unwrap();
        let fresh = model
            .evaluate(&request, false, Duration::ZERO, &check)
            .unwrap();
        println!(
            "{} reuse {:?}, fresh {:?}",
            input.name, cached.timings, fresh.timings
        );
        assert_eq!(cached.scores.len(), expected.results.len());
        assert_eq!(fresh.scores.len(), expected.results.len());
        for ((actual, fresh), ranked) in cached
            .scores
            .iter()
            .zip(&fresh.scores)
            .zip(&expected.results)
        {
            for scores in [actual, fresh] {
                assert_eq!(scores.len(), ranked.scores.len());
                let order = order(scores);
                let expected_order = self::order(&ranked.scores);
                assert_eq!(
                    order.first(),
                    expected_order.first(),
                    "{} winner",
                    input.name
                );
                assert_eq!(&order[..input.top_k], ranked.top_k, "{} top-k", input.name);
                assert_eq!(order, expected_order, "{} order", input.name);
                let (kept, text) = render(input, &order);
                assert_eq!(kept, ranked.kept, "{} kept items", input.name);
                assert_eq!(text, ranked.text, "{} rendered text", input.name);
            }
            collect_errors(&mut cached_errors, actual, &ranked.scores);
            collect_errors(&mut fresh_errors, fresh, &ranked.scores);
            collect_errors(&mut carry_errors, actual, fresh);
        }
        let product = model
            .score(&input.context, &items, &questions, &|| false)
            .unwrap();
        assert_eq!(product.scores.len(), expected.results.len());
        for (actual, ranked) in product.scores.iter().zip(&expected.results) {
            assert_eq!(actual.len(), ranked.scores.len());
            assert_eq!(
                order(actual).first(),
                ranked.top_k.first(),
                "{} product winner",
                input.name
            );
        }
    }
    check_errors("cached vs reference", &cached_errors, SCORE_TOLERANCE);
    check_errors("fresh vs reference", &fresh_errors, SCORE_TOLERANCE);
    check_errors("cached vs fresh", &carry_errors, SCORE_TOLERANCE);
    verify_limits_and_cancellation(&model);
    verify_shared_finalist_window(&model);
}

fn compare_tokens(actual: &input::Tokens, expected: &Encoded) {
    assert_eq!(actual.ids, expected.ids);
    assert_eq!(actual.offsets, expected.offsets);
}

fn order(scores: &[f32]) -> Vec<usize> {
    let mut items: Vec<_> = (0..scores.len()).collect();
    items.sort_by(|&a, &b| scores[b].total_cmp(&scores[a]).then(a.cmp(&b)));
    items
}

fn render(input: &Case, order: &[usize]) -> (Vec<usize>, String) {
    let mut remaining = input.budget_bytes;
    let mut kept = Vec::new();
    for &index in order {
        let cost = input.items[index].len() + 1;
        if cost <= remaining {
            kept.push(index);
            remaining -= cost;
        }
    }
    kept.sort_unstable();
    let text = kept
        .iter()
        .map(|&index| format!("{}\n", input.items[index]))
        .collect();
    (kept, text)
}

fn collect_errors(errors: &mut Vec<f32>, actual: &[f32], expected: &[f32]) {
    assert_eq!(actual.len(), expected.len());
    errors.extend(actual.iter().zip(expected).map(|(a, e)| (a - e).abs()));
}

fn check_errors(label: &str, errors: &[f32], (max_bound, mean_bound): (f32, f32)) {
    assert!(!errors.is_empty() && errors.iter().all(|v| v.is_finite()));
    let max = errors.iter().copied().fold(0.0, f32::max);
    let mean = errors.iter().sum::<f32>() / errors.len() as f32;
    println!(
        "{label}: {} comparisons, max {max:.9}, mean {mean:.9}",
        errors.len()
    );
    assert!(
        max <= max_bound && mean <= mean_bound,
        "{label} exceeded score tolerance"
    );
}

fn verify_limits_and_cancellation(model: &Model) {
    let cancelled = model.score("Inventory", &["blue cabinet"], &["cabinet color"], &|| true);
    assert!(matches!(cancelled, Err(Error::Cancelled)));
    let checks = Cell::new(0);
    let cancelled = model.score("Inventory", &["blue cabinet"], &["cabinet color"], &|| {
        checks.set(checks.get() + 1);
        checks.get() > 12
    });
    assert!(matches!(cancelled, Err(Error::Cancelled)));
    let timeout = model.score_with_timeout(
        "Inventory",
        &["blue cabinet"],
        &["cabinet color"],
        Duration::ZERO,
        &|| false,
    );
    assert!(matches!(timeout, Err(Error::Timeout)));
    let retried = model
        .score("Inventory", &["blue cabinet"], &["cabinet color"], &|| {
            false
        })
        .unwrap();
    assert_eq!(retried.scores, [vec![1.0]]);
    assert_eq!(retried.timings.windows, 1);

    let long_item = " alpha".repeat(input::WINDOW_TOKENS + 200) + " unique suffix";
    let request = Request::new(
        &model.tokenizer,
        "",
        &[&long_item],
        &["unique suffix"],
        Mode::Product,
        &|| Ok(()),
    )
    .unwrap();
    assert!(request.windows.len() > 1);
    let ids: Vec<_> = request
        .segments
        .iter()
        .flat_map(|segment| {
            assert_eq!(segment.item, 0);
            request.segment_ids(segment).iter().copied()
        })
        .collect();
    assert_eq!(ids, request.items[0].ids);
    assert!(request.items[0].offsets.last().unwrap().1 >= long_item.len());

    let too_long = " x".repeat(9 * input::WINDOW_TOKENS);
    assert!(matches!(
        model.score("", &[&too_long], &["x"], &|| false),
        Err(Error::Limit("window count")),
    ));
}

fn verify_shared_finalist_window(model: &Model) {
    // The matching suffix goes past the first 256-token segment.
    let long_tail = " archived".repeat(270) + " The observatory lens is in the yellow locker.";
    let distractors = [
        "The dispatch log is in the blue cabinet.",
        "The boiler is in the west room.",
    ];
    for (items, winner, split) in [
        ([long_tail.as_str(), distractors[0], distractors[1]], 0, 1),
        ([distractors[0], distractors[1], long_tail.as_str()], 2, 3),
    ] {
        let context = "Storage inventory";
        let questions = [
            "the storage location of the observatory lens",
            "the location of the boiler",
        ];
        let whole = model.score(context, &items, &questions, &|| false).unwrap();
        let check = || Ok(());
        let mut ragged = Request::new(
            &model.tokenizer,
            context,
            &items,
            &questions,
            Mode::Product,
            &check,
        )
        .unwrap();
        assert_eq!(ragged.segments.len(), 4);
        ragged.windows = vec![
            Window { segments: 0..split },
            Window {
                segments: split..ragged.segments.len(),
            },
        ];
        let ragged = model
            .evaluate(&ragged, true, Duration::ZERO, &check)
            .unwrap();
        assert_eq!(ragged.timings.windows, 2 + questions.len());
        assert_eq!(order(&whole.scores[0])[0], winner);
        assert_eq!(order(&ragged.scores[0])[0], winner);
        let mut errors = Vec::new();
        for (actual, expected) in ragged.scores.iter().zip(&whole.scores) {
            collect_errors(&mut errors, actual, expected);
        }
        check_errors("ragged vs single product window", &errors, SCORE_TOLERANCE);
    }
}

#[test]
fn fails_loading_an_absent_checkpoint() {
    fn send_sync<T: Send + Sync>() {}
    send_sync::<Model>();

    let error = Model::load(Path::new("absent-local-model"), Device::Cpu)
        .err()
        .unwrap();
    assert!(matches!(error, Error::Checkpoint("config.json")));
}

#[test]
fn score_reduction_rejects_empty_and_non_finite_mass() {
    assert!(matches!(
        reduce(&[[0.0; 4]], &mut [0.0]),
        Err(Error::InvalidOutput)
    ));
    assert!(matches!(
        reduce(&[[1.0, 1.0, f32::NAN, 1.0]], &mut [0.0]),
        Err(Error::InvalidOutput)
    ));
    let mut scores = [0.0; 2];
    reduce(&[[0.1, 0.2, 0.2, 0.4], [0.2, 0.4, 0.4, 0.8]], &mut scores).unwrap();
    assert_eq!(scores, [0.5, 1.0]);
}
