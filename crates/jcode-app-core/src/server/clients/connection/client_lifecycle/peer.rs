//! What the OS proves about the process on the other end of a daemon socket,
//! and which clients that makes the owner's own UI.

use crate::transport::Stream;

/// How far the daemon trusts a socket peer, from what the OS reports about it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Peer {
    /// Another user, or a platform that cannot tell.
    Unverified,
    /// A raw WebSocket connection authenticated only for phone access.
    PhoneGateway,
    /// A process of the daemon's own user.
    SameUser,
    /// A same-user process running the daemon's binary or an installed Jcode build.
    JcodeBuild,
}

impl Peer {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn of(stream: &Stream) -> Self {
        if !stream
            .peer_cred()
            .is_ok_and(|cred| cred.uid() == jcode_sys::geteuid())
        {
            return Self::Unverified;
        }
        if runs_jcode_build(stream) {
            Self::JcodeBuild
        } else {
            Self::SameUser
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub(super) fn of(_: &Stream) -> Self {
        Self::Unverified
    }

    pub(super) fn is_jcode_build(self) -> bool {
        self == Self::JcodeBuild
    }

    pub(super) fn can_change_server_route_pin(self) -> bool {
        self.has_same_user_credentials()
    }

    pub(super) fn has_same_user_credentials(self) -> bool {
        matches!(self, Self::SameUser | Self::JcodeBuild)
    }

    /// Whether this client is the owner's own UI, the only one that sees and
    /// answers owner approvals: the local TUI, or a local Desktop panel. A Desktop
    /// reaches the daemon through its bundle's API bridge, which is not an
    /// installed build, so for it the same user is the bar. Remote and paired
    /// Desktop transports and every other client never qualify.
    pub(super) fn owner_ui(self, client_name: Option<&str>) -> bool {
        let Some(name) = client_name else {
            return false;
        };
        if name == "jcode-tui" {
            return self.is_jcode_build();
        }
        let role = name.split_once('/').map_or(name, |(role, _version)| role);
        matches!(role, "jcode-desktop-panel" | "jcode-desktop-private-seat")
            && matches!(self, Self::SameUser | Self::JcodeBuild)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn runs_jcode_build(stream: &Stream) -> bool {
    let Ok((_, peer)) = crate::tool::peer_process(stream) else {
        return false;
    };
    let Ok(peer) = peer.canonicalize() else {
        return false;
    };
    if std::env::current_exe()
        .and_then(|path| path.canonicalize())
        .is_ok_and(|path| path == peer)
    {
        return true;
    }
    // A shared daemon and its TUI can run different installed revisions.
    let Ok(home) = crate::storage::jcode_dir() else {
        return false;
    };
    let Ok(versions) = home.join("builds/versions").canonicalize() else {
        return false;
    };
    peer.strip_prefix(versions).is_ok_and(|relative| {
        relative.components().count() == 2
            && relative.file_name().is_some_and(|name| name == "jcode")
    })
}

#[cfg(test)]
mod tests {
    use super::Peer;

    #[test]
    fn worker_budget_credentials_exclude_phone_and_unverified_peers() {
        assert!(Peer::SameUser.has_same_user_credentials());
        assert!(Peer::JcodeBuild.has_same_user_credentials());
        assert!(!Peer::PhoneGateway.has_same_user_credentials());
        assert!(!Peer::Unverified.has_same_user_credentials());
    }

    #[test]
    fn owner_ui_is_the_local_tui_or_a_local_desktop_panel() {
        let cases = [
            (Peer::JcodeBuild, "jcode-tui", true),
            (Peer::SameUser, "jcode-tui", false),
            (Peer::JcodeBuild, "jcode-tui/1.2.3", false),
            (Peer::SameUser, "jcode-desktop-panel/1.2.3", true),
            (Peer::JcodeBuild, "jcode-desktop-panel/1.2.3", true),
            (Peer::SameUser, "jcode-desktop-private-seat/1.2.3", true),
            (Peer::Unverified, "jcode-desktop-panel/1.2.3", false),
            (Peer::JcodeBuild, "jcode-desktop-remote/1.2.3", false),
            (Peer::JcodeBuild, "jcode-desktop-paired/1.2.3", false),
            (Peer::JcodeBuild, "jcode-desktop-state/1.2.3", false),
            (Peer::JcodeBuild, "jcode-ios/1.2.3", false),
            (Peer::JcodeBuild, "sdk", false),
        ];
        for (peer, name, owner) in cases {
            assert_eq!(peer.owner_ui(Some(name)), owner, "{peer:?} {name}");
        }
        assert!(!Peer::JcodeBuild.owner_ui(None));
    }
}
