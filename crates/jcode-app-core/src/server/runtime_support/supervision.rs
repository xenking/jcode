use super::owner_stop;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupervisedTurn {
    Serve,
    WaitForDaemon,
    WaitForClient,
}

pub fn supervised_turn(socket: &Path, listener_live: bool) -> SupervisedTurn {
    if listener_live {
        SupervisedTurn::WaitForDaemon
    } else if !matches!(owner_stop::peek(socket), Ok(None)) {
        SupervisedTurn::WaitForClient
    } else {
        SupervisedTurn::Serve
    }
}
