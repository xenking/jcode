use jcode_command_risk::{GateOutcome, Justification, RiskContext, assess, gate};
use serde_json::Value;
use std::{fs, path::PathBuf};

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

/// Every rule a fixture row may carry, with the verdict class it implies. A
/// refusing rule also names the reason the gate must give, so a row cannot
/// stay refused for some other reason than the one it is labelled with.
const RULES: &[(&str, &str, &[&str])] = &[
    // Allowed. Rows from before the principles keep their original reason.
    ("read-only", "safe", &[]),
    ("scratch-path", "safe", &[]),
    ("fresh-temp", "safe", &[]),
    ("isolated-runtime-helper", "safe", &[]),
    ("isolated-test-shim", "safe", &[]),
    // Principle 1: rebinding HOME or a temporary root destroys nothing.
    ("rebinding-only", "safe", &[]),
    ("unchecked-mktemp-without-mutation", "safe", &[]),
    // Principle 3: a variable bound to a literal gets the literal's verdict.
    ("literal-variable", "safe", &[]),
    // Principle 4: tightenings from the first round that closed no bypass.
    ("concrete-target", "safe", &[]),
    ("reversible-edit", "safe", &[]),
    ("cloned-repository-script", "safe", &[]),
    ("exec-redirect-only", "safe", &[]),
    // Principle 5: refused.
    (
        "unchecked-mktemp-mutation",
        "undecidable",
        &["unchecked `mktemp`"],
    ),
    (
        "repo-mutation",
        "dangerous",
        &["uncommitted work", "repository's `.git`"],
    ),
    ("remote-mutation", "dangerous", &["remote machine"]),
    (
        "generated-script-execution",
        "undecidable",
        &["written in the same call"],
    ),
    (
        "operand-from-command-output",
        "undecidable",
        &[
            "computed at runtime",
            "selected at runtime",
            "cannot be proven",
        ],
    ),
    // The straight-line rule: a value a loop, function body or call sets is
    // unknown. `was` keeps the rule these rows had before it.
    (
        "set-outside-straight-line",
        "undecidable",
        &[
            "computed at runtime",
            "could not be determined",
            "selected at runtime",
        ],
    ),
    (
        "assignment-on-one-branch",
        "undecidable",
        &["assigned only when"],
    ),
    (
        "sourced-environment",
        "undecidable",
        &[
            "computed at runtime",
            "cannot be proven",
            "could not be determined",
        ],
    ),
    (
        "function-argument-from-case",
        "undecidable",
        &["computed at runtime"],
    ),
    (
        "program-from-search-result",
        "undecidable",
        &["`find -exec` runs"],
    ),
    (
        "unparseable-quoting",
        "undecidable",
        &["computed at runtime", "cannot be proven"],
    ),
    // Outside the closed grammar: the construct in the command (`read`, a
    // function definition, `command -v`, a bare computed program) withdraws the
    // loosening, so a target that needed a same-command value is refused. `was`
    // keeps the rule the row had while the loosening was unconditional.
    (
        "conservative-mode",
        "undecidable",
        &[
            "computed at runtime",
            "could not be determined",
            "runs a script selected at runtime",
            "written in the same call",
            "would delete part of a Git checkout",
            "takes its operands from the preceding pipe",
        ],
    ),
];

#[test]
fn replay_destructive_commands() {
    let source = jcode_env::var_os("RISK_REPLAY_JSONL");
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
            ..Default::default()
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
        if jcode_env::var_os("RISK_REPLAY_EXPLAIN_ALL").is_some() && verdict != "allow" {
            println!("{}", assessment.explanation());
        }
        if source.is_none() {
            let expected = row["expected"].as_str().expect("expected verdict");
            let rule = row["rule"].as_str().expect("rule");
            let (_, implied, reasons) = RULES
                .iter()
                .find(|(name, _, _)| *name == rule)
                .unwrap_or_else(|| panic!("row {id}: unknown rule {rule}"));
            assert_eq!(
                *implied, expected,
                "row {id}: rule {rule} implies {implied}"
            );
            let reason_given = assessment
                .findings
                .iter()
                .filter(|finding| finding.level == assessment.level)
                .any(|finding| reasons.iter().any(|reason| finding.reason.contains(reason)));
            if (expected == "safe") != (verdict == "allow") || (expected != "safe" && !reason_given)
            {
                mismatches.push((id, expected.to_owned(), verdict, class));
                if jcode_env::var_os("RISK_REPLAY_EXPLAIN").is_some() {
                    eprintln!("row {id}: {}", assessment.explanation());
                }
            }
        }
    }
    assert_eq!(count, if source.is_some() { 163 } else { 156 });
    assert!(mismatches.is_empty(), "verdict mismatches: {mismatches:?}");
}
