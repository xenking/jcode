use std::{
    error::Error,
    path::PathBuf,
    time::{Duration, Instant},
};

use jcode_context_scorer::{Device, Model};
use serde_json::json;

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args_os().skip(1);
    let directory = PathBuf::from(args.next().ok_or("expected model directory")?);
    let (device, mixed) = match args.next().as_deref().and_then(|v| v.to_str()) {
        Some("cpu") => (Device::Cpu, false),
        Some("metal") => (Device::Metal, false),
        Some("metal-mixed") => (Device::Metal, true),
        _ => return Err("expected cpu, metal, or metal-mixed".into()),
    };
    let cycles = args
        .next()
        .as_deref()
        .and_then(|v| v.to_str())
        .map(str::parse)
        .transpose()?
        .unwrap_or(5usize);
    if cycles == 0 || args.next().is_some() {
        return Err("usage: scorer_bench MODEL {cpu|metal|metal-mixed} [cycles]".into());
    }
    let start = Instant::now();
    let model = if mixed {
        Model::load_metal_mixed_precision(&directory)?
    } else {
        Model::load(&directory, device)?
    };
    let load = start.elapsed();
    println!(
        "{}",
        json!({
            "schema": 1,
            "event": "load",
            "device": format!("{device:?}"),
            "precision": if mixed { "fp16-mlp" } else { "fp32" },
            "load_us": micros(load),
        })
    );
    let one = ["the telescope lens storage location"];
    let two = [
        "the telescope lens storage location",
        "the backup generator fuel location",
    ];
    let sizes = [24, 96, 192];
    let mut matrix = Vec::new();
    for size in sizes {
        let mut input: Vec<_> = (0..size)
            .map(|id| {
                format!("Observation {id}: transit results were archived for the winter survey.")
            })
            .collect();
        input[size / 4] = "The telescope lens is stored in the blue cabinet.".into();
        input[3 * size / 4] = "The backup generator fuel is stored in the north shed.".into();
        matrix.push(input);
    }
    for cycle in 0..=cycles {
        for input in &matrix {
            for questions in [&one[..], &two[..]] {
                let items: Vec<_> = input.iter().map(String::as_str).collect();
                let start = Instant::now();
                let output = model.score_with_timeout(
                    "Inventory of the observatory.",
                    &items,
                    questions,
                    Duration::from_secs(120),
                    &|| false,
                );
                let wall = start.elapsed();
                let event = if cycle == 0 { "warmup" } else { "sample" };
                match output {
                    Ok(output) => {
                        let winners = output
                            .scores
                            .iter()
                            .map(|scores| {
                                scores
                                    .iter()
                                    .enumerate()
                                    .max_by(|a, b| a.1.total_cmp(b.1).then_with(|| b.0.cmp(&a.0)))
                                    .map(|(id, _)| id)
                            })
                            .collect::<Vec<_>>();
                        let expected = [Some(input.len() / 4), Some(3 * input.len() / 4)];
                        let accepted = winners == expected[..questions.len()];
                        println!(
                            "{}",
                            json!({
                                "event": event,
                                "cycle": cycle,
                                "items": items.len(),
                                "questions": questions.len(),
                                "item_bytes": items.iter().map(|line| line.len()).sum::<usize>(),
                                "windows": output.timings.windows,
                                "prefill_tokens": output.timings.prefill_tokens,
                                "question_tokens": output.timings.question_tokens,
                                "tokenize_us": micros(output.timings.tokenize),
                                "prefill_us": micros(output.timings.prefill),
                                "question_us": micros(output.timings.score),
                                "reduce_us": micros(output.timings.reduce),
                                "wall_us": micros(wall),
                                "winners": winners,
                                "accepted": accepted,
                            })
                        );
                    }
                    Err(error) => {
                        println!(
                            "{}",
                            json!({
                                "event": event,
                                "cycle": cycle,
                                "items": items.len(),
                                "questions": questions.len(),
                                "wall_us": micros(wall),
                                "error": error.to_string(),
                            })
                        );
                        return Err(error.into());
                    }
                }
            }
        }
    }
    Ok(())
}

fn micros(duration: Duration) -> u64 {
    duration.as_micros() as u64
}
