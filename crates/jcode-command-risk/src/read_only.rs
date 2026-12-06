use crate::{RiskContext, RiskLevel, assess, tokenize};

/// A command whose executable and arguments were checked for read-only use.
/// Run it as an argv, never as shell source.
#[derive(Debug)]
pub struct ReadOnlyCommand {
    program: &'static str,
    args: Vec<String>,
}

impl ReadOnlyCommand {
    pub fn prove(command: &str, ctx: &RiskContext) -> Result<Self, String> {
        if command.contains([
            '\0', '\n', '\r', ';', '&', '|', '<', '>', '$', '`', '(', ')', '\\', '*', '?', '[',
            ']', '{', '}', '~',
        ]) {
            return Err("shell operators, redirections and expansions are not supported".into());
        }
        // The destructive gate finds known risks. No findings are not evidence
        // for arbitrary programs or shell syntax.
        let assessment = assess(command, ctx);
        if assessment.level != RiskLevel::Safe {
            return Err(assessment.explanation().trim().into());
        }
        let mut words = tokenize(command).into_iter().map(|word| word.text);
        let name = words.next().ok_or("empty command")?;
        let args: Vec<_> = words.collect();
        let program = match name.as_str() {
            "pwd" if args.is_empty() => "/bin/pwd",
            "ls" => "/bin/ls",
            "cat" => "/bin/cat",
            "head" => "/usr/bin/head",
            "wc" => "/usr/bin/wc",
            "grep" => "/usr/bin/grep",
            _ => return Err(format!("no read-only proof for command {name:?}")),
        };
        for arg in &args {
            if arg.starts_with('-')
                && !(name == "ls" && matches!(arg.as_str(), "-a" | "-l" | "-la" | "-al" | "-1"))
            {
                return Err(format!("no read-only proof for {name} option {arg:?}"));
            }
        }
        Ok(Self { program, args })
    }

    pub fn argv(&self) -> (&'static str, &[String]) {
        (self.program, &self.args)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_proven_argv_is_admitted() {
        let ctx = RiskContext::default();
        let command = ReadOnlyCommand::prove("cat 'path with spaces'", &ctx).unwrap();
        assert_eq!(
            command.argv(),
            ("/bin/cat", [String::from("path with spaces")].as_slice())
        );
        assert!(ReadOnlyCommand::prove("ls -la src", &ctx).is_ok());
        for input in [
            "touch unwritten",
            "cat file > unwritten",
            "pwd; touch unwritten",
            "cat $(echo file)",
            "./cat file",
            "git status",
            "grep --pre=tool file",
        ] {
            assert!(ReadOnlyCommand::prove(input, &ctx).is_err(), "{input}");
        }
    }
}
