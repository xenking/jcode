use jcode_command_risk::{GateOutcome, Justification, RiskContext, assess, gate};
use serde_json::Value;
use std::{env, fs, path::PathBuf};

fn reason_class(reason: &str) -> &'static str {
    for (fragment, class) in [
        ("is computed at runtime", "computed"),
        ("reassigns", "reassignment"),
        ("could not be identified statically", "unknown-program"),
        ("which may modify files", "may-modify"),
        ("could not be determined", "unknown-directory"),
    ] {
        if reason.contains(fragment) {
            return class;
        }
    }
    "other"
}

#[test]
fn replay_destructive_commands() {
    let source = env::var_os("RISK_REPLAY_JSONL");
    let input = match &source {
        Some(path) => fs::read_to_string(path).expect("read replay input"),
        None => include_str!("fixtures/destructive_commands.jsonl").to_owned(),
    };
    let mut mismatches = Vec::new();
    let mut count = 0;
    println!("row\tverdict\treason class");
    for (offset, line) in input.lines().enumerate() {
        let row: Value = serde_json::from_str(line)
            .unwrap_or_else(|_| panic!("invalid JSON at line {}", offset + 1));
        let id = row["row"].as_u64().unwrap_or(offset as u64 + 1);
        count += 1;
        let Some(command) = row["command"].as_str() else {
            assert!(source.is_some(), "missing fixture command at row {id}");
            println!("{id}\tunreplayable\tmissing-command");
            continue;
        };
        let ctx = RiskContext {
            working_dir: row["cwd"].as_str().map(PathBuf::from),
            home_dir: Some("/home/replay".into()),
            scratch_dir: Some("/tmp/jcode-replay/scratch".into()),
            temp_dir: Some("/tmp/jcode-replay/temp".into()),
        };
        let assessment = assess(command, &ctx);
        let verdict = match gate(&assessment, &Justification::default()) {
            GateOutcome::Allow => "allow",
            GateOutcome::Reflect { .. } => "reflect",
            GateOutcome::Deny { .. } => "deny",
        };
        let class = assessment
            .findings
            .iter()
            .find(|finding| finding.level == assessment.level)
            .map_or("none", |finding| reason_class(&finding.reason));
        println!("{id}\t{verdict}\t{class}");
        if source.is_none() {
            let expected = row["expected"].as_str().expect("expected verdict");
            assert!(matches!(expected, "safe" | "dangerous" | "undecidable"));
            assert!(row["rule"].as_str().is_some_and(|rule| !rule.is_empty()));
            if (expected == "safe") != (verdict == "allow") {
                mismatches.push((id, expected.to_owned(), verdict, class));
                if env::var_os("RISK_REPLAY_EXPLAIN").is_some() {
                    eprintln!("row {id}: {}", assessment.explanation());
                }
            }
        }
    }
    assert_eq!(count, if source.is_some() { 163 } else { 156 });
    assert!(mismatches.is_empty(), "verdict mismatches: {mismatches:?}");
}
