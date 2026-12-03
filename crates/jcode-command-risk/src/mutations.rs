use super::{DESTRUCTIVE_COMMANDS, RiskContext, RiskFinding, RiskLevel, Token, paths, tokenize};

pub(super) fn assess_other_mutations(
    program_name: &str,
    tokens: &[Token],
    ctx: &RiskContext,
    findings: &mut Vec<RiskFinding>,
) {
    if program_name == "sed"
        && let Some((index, flag)) = tokens.iter().enumerate().skip(1).find(|(_, t)| {
            t.text == "--in-place" || t.text.starts_with("--in-place=") || t.text.starts_with("-i")
        })
    {
        let mut args = &tokens[index + 1..];
        if flag.text == "-i" && args.first().is_some_and(|arg| arg.text.is_empty()) {
            args = &args[1..];
        }
        if !matches!(args, [script, files @ ..] if !script.is_flag() && !files.is_empty()
            && files.iter().all(|file| paths::is_proven_disposable_word(&file.text, ctx)))
        {
            findings.push(RiskFinding {
                level: RiskLevel::Confirm,
                reason: "`sed -i` replaces files in place; operate on a copy in scratch instead"
                    .into(),
                target: Some("sed -i".into()),
            });
        }
    }
    if program_name == "cargo"
        && tokens.get(1).is_some_and(|action| action.text == "fmt")
        && tokens.iter().any(|arg| arg.text == "--all")
        && !tokens.iter().any(|arg| arg.text == "--check")
        && !paths::is_proven_disposable_word(".", ctx)
    {
        findings.push(RiskFinding {
            level: RiskLevel::Confirm,
            reason: "`cargo fmt --all` rewrites the workspace; preview with `--check` or scope the format instead".into(),
            target: Some("cargo fmt --all".into()),
        });
    }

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

    if program_name == "mv"
        && tokens[1..].iter().any(|word| {
            word.text.contains('$')
                || (std::path::Path::new(&word.text)
                    .file_name()
                    .is_some_and(|name| name == ".env")
                    && !paths::is_proven_disposable_word(&word.text, ctx))
        })
    {
        findings.push(RiskFinding {
            level: RiskLevel::Confirm,
            reason: "`mv` may remove or overwrite an unverified target; use literal paths or disposable files instead".into(),
            target: Some("mv".into()),
        });
    }
}
