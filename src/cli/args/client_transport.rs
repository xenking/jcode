use super::{Args, Command};

pub(in crate::cli) enum ServerlessTarget<'a> {
    ExistingSocket,
    Ssh(&'a str),
    Gateway(Option<&'a str>),
}

impl Args {
    pub(in crate::cli) fn explicit_serverless(&self) -> bool {
        self.serverless && !self.no_serverless
    }

    pub(in crate::cli) fn force_local_runtime(&self) -> bool {
        self.no_serverless
    }

    pub(in crate::cli) fn has_socket_override(&self) -> bool {
        self.socket.is_some()
    }

    pub(in crate::cli) fn apply_socket_override(&self) {
        if let Some(socket) = &self.socket {
            crate::server::set_socket_path(socket);
        }
    }

    pub(in crate::cli) fn serverless_target(
        &self,
        default_enabled: impl FnOnce(bool) -> bool,
    ) -> Option<ServerlessTarget<'_>> {
        let url = self
            .serverless_url
            .as_deref()
            .filter(|url| !url.trim().is_empty());
        if self.no_serverless {
            return None;
        }
        if !self.serverless
            && !crate::session_policy::should_default_to_serverless(
                self.serverless,
                self.no_serverless,
                self.command.is_some(),
                self.socket.is_some(),
                || default_enabled(url.is_some()),
            )
        {
            return None;
        }
        if matches!(self.command, Some(Command::Run { .. })) {
            return Some(ServerlessTarget::Gateway(url));
        }
        if self.socket.is_some() {
            return Some(ServerlessTarget::ExistingSocket);
        }
        let host = self.serverless_host.as_deref().map(str::trim);
        Some(match host.filter(|host| !host.is_empty()) {
            Some(host) => ServerlessTarget::Ssh(host),
            None => ServerlessTarget::Gateway(url),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn implicit_serverless_is_only_for_plain_interactive_sessions() {
        let parse = |args: &[&str]| Args::try_parse_from([&["jcode"], args].concat()).unwrap();
        assert!(matches!(
            parse(&[]).serverless_target(|_| true),
            Some(ServerlessTarget::Gateway(None))
        ));
        assert!(parse(&[]).serverless_target(|_| false).is_none());
        for argv in [
            &["--no-serverless"][..],
            &["--socket", "/private/daemon.sock"],
            &["run", "prompt"],
            &["serve"],
            &["api-bridge"],
        ] {
            assert!(
                parse(argv).serverless_target(|_| true).is_none(),
                "{argv:?}"
            );
        }
    }

    #[test]
    fn explicit_serverless_preserves_transport_precedence() {
        let parse = |args: &[&str]| {
            Args::try_parse_from([&["jcode", "--serverless"], args].concat()).unwrap()
        };
        assert!(matches!(
            parse(&["--socket", "/private/daemon.sock"]).serverless_target(|_| false),
            Some(ServerlessTarget::ExistingSocket)
        ));
        assert!(matches!(
            parse(&[
                "--serverless-host",
                " local-gateway ",
                "--serverless-url",
                "unused"
            ])
            .serverless_target(|_| false),
            Some(ServerlessTarget::Ssh("local-gateway"))
        ));
        assert!(matches!(
            parse(&[
                "--serverless-host",
                " ",
                "--serverless-url",
                "http://localhost"
            ])
            .serverless_target(|_| false),
            Some(ServerlessTarget::Gateway(Some("http://localhost")))
        ));
    }
}
