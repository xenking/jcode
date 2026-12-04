use super::{DESTRUCTIVE_COMMANDS, RiskContext, RiskFinding, RiskLevel, Token, paths, tokenize};

pub(super) fn assess_other_mutations(
    program_name: &str,
    tokens: &[Token],
    ctx: &RiskContext,
    findings: &mut Vec<RiskFinding>,
) {
    if program_name == "ssh" {
        for word in &tokens[1..] {
            if tokenize::split_segments(&word.text).iter().any(|args| {
                args.first().is_some_and(|program| {
                    DESTRUCTIVE_COMMANDS.contains(&program.basename().as_str())
                        || matches!(
                            program.text.as_str(),
                            "kill" | "pkill" | "killall" | "mv" | "chown"
                        )
                })
            }) {
                findings.push(RiskFinding {
                    level: RiskLevel::Confirm,
                    reason: "`ssh` runs a mutating command on a remote machine; verify its target separately instead".into(),
                    target: Some("ssh".into()),
                });
                return;
            }
        }
    }

    // `mv` replaces its destination, so an operand the shell computes from
    // something this guard cannot see is as unknown as an `rm` operand.
    if program_name == "mv"
        && tokens[1..].iter().any(|word| {
            let raw = &word.text;
            if raw.contains(crate::word_ops::RUNTIME_LEAF) {
                paths::classify_target(&paths::expand(raw, ctx), raw, false, ctx)
                    .is_some_and(|finding| !finding.level.runs_immediately())
            } else {
                raw.contains('$')
            }
        })
    {
        findings.push(RiskFinding {
            level: RiskLevel::Confirm,
            reason: "`mv` may overwrite a target computed at runtime; use literal paths instead"
                .into(),
            target: Some("mv".into()),
        });
    }
}
