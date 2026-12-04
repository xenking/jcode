//! Blocking wait for the egress proxy a turn requires before it can continue.

use crate::agent::Agent;
use crate::terminal_eprintln as eprintln;
use jcode_base::egress::RequiredProxyUnavailable;

impl Agent {
    pub(super) async fn wait_for_egress_blocking(
        &self,
        proxy: &RequiredProxyUnavailable,
        print_output: bool,
    ) -> bool {
        crate::egress_wait::until_reachable(
            self.session.id(),
            proxy,
            &self.graceful_shutdown,
            |phase| {
                if print_output {
                    eprintln!("[{phase}]");
                }
            },
            || {},
        )
        .await
    }
}
