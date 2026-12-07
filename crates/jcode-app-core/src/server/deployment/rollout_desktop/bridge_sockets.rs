#[cfg(not(target_os = "macos"))]
use super::process_exists;
use super::{BridgeProcess, output};
#[cfg(target_os = "macos")]
use super::{INSPECTION_ATTEMPTS, same_path};
use anyhow::Result;
use std::path::{Path, PathBuf};
use std::process::Command;
#[cfg(target_os = "macos")]
use std::time::Duration;

#[derive(Default)]
pub(super) struct UnixSockets {
    pub(super) paths: Vec<PathBuf>,
    pub(super) devices: Vec<String>,
    pub(super) peers: Vec<String>,
    pub(super) descriptors: usize,
}

pub(super) fn parse_unix_sockets(listing: &str) -> UnixSockets {
    let mut sockets = UnixSockets::default();
    for line in listing.lines() {
        if line.starts_with('f') {
            sockets.descriptors += 1;
        } else if let Some(device) = line.strip_prefix('d') {
            sockets.devices.push(device.to_owned());
        } else if let Some(name) = line.strip_prefix('n') {
            if let Some(peer) = name.strip_prefix("->") {
                sockets.peers.push(peer.to_owned());
            } else if Path::new(name).is_absolute() {
                sockets.paths.push(PathBuf::from(name));
            }
        }
    }
    sockets
}

pub(super) fn unix_sockets(pid: u32) -> Result<UnixSockets> {
    let listing =
        output(Command::new("lsof").args(["-nP", "-a", "-p", &pid.to_string(), "-U", "-Ffdn"]))?;
    Ok(parse_unix_sockets(&listing))
}

#[cfg(target_os = "macos")]
pub(super) fn only_listener(sockets: &UnixSockets, socket: &Path) -> bool {
    sockets.descriptors == 1
        && sockets.peers.is_empty()
        && sockets.paths.len() == 1
        && same_path(&sockets.paths[0], socket)
        && sockets.devices.len() == sockets.descriptors
        && sockets.paths.len() + sockets.peers.len() == sockets.descriptors
}

#[cfg(target_os = "macos")]
pub(super) fn inspect_bridge_sockets(bridge: &BridgeProcess) -> Result<Option<UnixSockets>> {
    inspect_bridge_sockets_with(
        || unix_sockets(bridge.pid),
        || bridge.is_live(),
        std::thread::sleep,
    )
}

#[cfg(target_os = "macos")]
pub(super) fn inspect_bridge_sockets_with(
    mut sockets: impl FnMut() -> Result<UnixSockets>,
    mut is_live: impl FnMut() -> Result<bool>,
    mut wait: impl FnMut(Duration),
) -> Result<Option<UnixSockets>> {
    for attempt in 1.. {
        let observed = sockets();
        // lsof exit 1 is ambiguous. Only an independently verified exit may
        // excuse an inconclusive snapshot; a changed identity still errors.
        if !is_live()? {
            return Ok(None);
        }
        match observed {
            Ok(observed) => return Ok(Some(observed)),
            Err(error) if attempt == INSPECTION_ATTEMPTS => return Err(error),
            Err(_) => wait(Duration::from_millis(200)),
        }
    }
    unreachable!()
}

#[cfg(not(target_os = "macos"))]
pub(super) fn inspect_bridge_sockets(bridge: &BridgeProcess) -> Result<Option<UnixSockets>> {
    match unix_sockets(bridge.pid) {
        Ok(observed) => Ok(Some(observed)),
        Err(_) if !process_exists(bridge.pid) => Ok(None),
        Err(error) => Err(error),
    }
}
