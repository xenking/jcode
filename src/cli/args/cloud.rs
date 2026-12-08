use super::*;

#[derive(Subcommand, Debug)]
pub(crate) enum CloudCommand {
    /// Inspect or update the managed cloud runtime without interrupting work.
    Runtime {
        #[command(subcommand)]
        action: CloudRuntimeCommand,
    },
    /// Transfer explicit project environment requirements without exposing values.
    Env {
        #[command(subcommand)]
        action: CloudEnvCommand,
    },
    /// Manage disposable remote machines with mandatory automatic expiry.
    Ephemeral {
        #[command(subcommand)]
        action: CloudEphemeralCommand,
    },
    /// Upload, list, verify, and view cloud-synced sessions
    Sessions {
        #[command(subcommand)]
        action: CloudSessionsCommand,
    },

    /// Prepare the destination without reading or moving a live session.
    #[command(hide = true)]
    Prepare {
        #[command(flatten)]
        target: CloudMoveTarget,
        #[arg(long)]
        json: bool,
    },

    /// Internal: report the supported coordinated migration protocol.
    #[command(hide = true)]
    GroupProtocol,

    /// Replace the cloud checkout with this local Git repository, keeping a backup.
    /// Does not move a conversation or copy authentication or ignored files.
    Replace {
        #[command(flatten)]
        target: CloudMoveTarget,
        /// Confirm replacing the cloud checkout after preserving a backup.
        #[arg(long)]
        yes: bool,
        /// Validate the incoming snapshot and destination without replacing files.
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
    },

    /// Internal: receive a repository-only replacement archive.
    #[command(hide = true)]
    ReplaceReceive {
        #[arg(long)]
        dry_run: bool,
    },

    /// Move a live session (transcript, repo state, env notes) to a cloud host
    /// and keep working there. Your local files stay editable. Git reconciles
    /// both sides when the session comes back with `jcode cloud return`.
    /// Copies the session's Jcode-owned OpenAI/Claude OAuth login securely to
    /// the chosen host. Other accounts and external credentials stay local.
    Move {
        /// Session ID or name. Defaults to the session this command runs in.
        #[arg(long)]
        session: Option<String>,
        /// Include another independent session sharing this repository (repeatable).
        #[arg(long = "include-session", conflicts_with = "session_only")]
        include_sessions: Vec<String>,
        /// Move only this session instead of its associated swarm.
        #[arg(long)]
        session_only: bool,
        #[command(flatten)]
        target: CloudMoveTarget,
        /// Allow moving while the session is mid-turn (the agent itself runs /cloud).
        #[arg(long)]
        allow_active: bool,
        /// Prepare and verify only. Do not hand ownership to the cloud host.
        #[arg(long)]
        dry_run: bool,
        /// After a successful move, attach this terminal to the cloud session.
        #[arg(long)]
        attach: bool,
        #[arg(long)]
        json: bool,
    },

    /// Bring back a moved session or its whole migrated group. Import the
    /// transcripts and merge cloud Git work into the local checkout once.
    Return {
        /// Session ID or name. Any member of a migrated group selects the entire group.
        #[arg(long)]
        session: Option<String>,
        #[command(flatten)]
        target: CloudMoveTarget,
        /// Bring the work back as refs only (refs/jcode-cloud/<session>/*) without touching the working tree.
        #[arg(long)]
        refs_only: bool,
        /// Keep local OAuth credentials instead of importing the cloud copy. Useful when recovering an old session after signing in again locally.
        #[arg(long)]
        keep_local_auth: bool,
        /// After returning, resume the session in this terminal.
        #[arg(long)]
        attach: bool,
        #[arg(long)]
        json: bool,
    },

    /// Show where moved sessions live and how their repos have diverged.
    Where {
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        json: bool,
    },

    /// Fork a session into the cloud: copy its transcript into a new child
    /// session, move only the child, and optionally start it on a task. The
    /// original session keeps running here.
    Fork {
        /// Session to fork. Defaults to the session this command runs in.
        #[arg(long)]
        session: Option<String>,
        /// First task for the forked agent. It runs detached on the host.
        #[arg(long)]
        prompt: Option<String>,
        #[command(flatten)]
        target: CloudMoveTarget,
        #[arg(long)]
        json: bool,
    },

    /// Send a message to a cloud session. The turn runs detached on the
    /// host; check it with `jcode cloud status` or `jcode cloud wait`.
    Send {
        #[arg(long)]
        session: String,
        message: String,
        #[arg(long)]
        json: bool,
    },

    /// Show whether a cloud session is running, idle or failed, with its
    /// latest messages and run log. Read-only.
    Status {
        #[arg(long)]
        session: String,
        /// Number of recent transcript messages to include.
        #[arg(long, default_value_t = 6)]
        messages: usize,
        #[arg(long)]
        json: bool,
    },

    /// Block until a cloud session's detached turn finishes, then print status.
    Wait {
        #[arg(long)]
        session: String,
        /// Give up after this many seconds (exit code 2).
        #[arg(long, default_value_t = 1800)]
        timeout: u64,
        #[arg(long, default_value_t = 6)]
        messages: usize,
        #[arg(long)]
        json: bool,
    },

    /// Print the tail of a cloud session's detached run log.
    Logs {
        #[arg(long)]
        session: String,
        #[arg(long, default_value_t = 200)]
        lines: usize,
    },

    /// Show recent failed /cloud and /local attempts recorded on this machine.
    Problems {
        #[arg(long, default_value_t = 5)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },

    /// Read-only health check of the cloud path: account machine state, SSH
    /// reachability, remote jcode version, moved sessions and recent failures.
    Doctor {
        #[command(flatten)]
        target: CloudMoveTarget,
        #[arg(long)]
        json: bool,
    },

    /// Internal: remote side of `cloud status` (prints JSON).
    #[command(hide = true)]
    Inspect {
        #[arg(long)]
        session: String,
        #[arg(long, default_value_t = 6)]
        messages: usize,
        #[arg(long, default_value_t = 40)]
        log_lines: usize,
    },

    /// Internal: remote side of `cloud send` (starts a detached turn).
    #[command(hide = true)]
    RunDetached {
        #[arg(long)]
        session: String,
        message: String,
    },

    /// Attach this terminal to a session that lives on a cloud host.
    Attach {
        #[arg(long)]
        session: Option<String>,
    },

    /// Show, wake, or stop the Jcode Cloud machine included with your Jcode
    /// subscription. Its disk persists while it sleeps.
    Machine {
        #[arg(value_enum, default_value = "status")]
        action: CloudMachineAction,
    },

    /// Internal: SSH ProxyCommand that wakes and authorizes the managed machine.
    #[command(hide = true)]
    Proxy {
        /// A machine registered with a self-hosted control plane.
        #[arg(long)]
        machine: Option<String>,
    },

    /// Internal: transfer one named OAuth account over the private SSH channel.
    #[command(hide = true)]
    Credentials {
        #[arg(long = "provider", id = "cloud_credential_provider")]
        provider: String,
        #[arg(long = "account", id = "cloud_credential_account")]
        account: String,
        /// Export to stdout instead of importing from stdin.
        #[arg(long)]
        export: bool,
    },

    /// Internal: import the account router's API keys, provider token stores
    /// and auto-switch pool from stdin over the private SSH channel.
    #[command(hide = true)]
    RouterCredentials,

    /// Internal: remote side of `cloud move` (reads a bundle tarball on stdin).
    #[command(hide = true)]
    Receive {
        #[arg(long)]
        json: bool,
    },

    /// Internal: remote side of `cloud move` commit phase.
    #[command(hide = true)]
    Activate {
        #[arg(long)]
        session: String,
        #[arg(long)]
        epoch: u64,
    },

    /// Internal: remote side of `cloud return` (writes a bundle tarball to stdout).
    #[command(hide = true)]
    Export {
        #[arg(long)]
        session: String,
        #[arg(long)]
        epoch: u64,
        /// Opt in only when the returning client can acknowledge completion.
        #[arg(long)]
        require_completion: bool,
    },

    /// Internal: acknowledge a durable local return and permanently fence the cloud owner.
    #[command(hide = true)]
    CompleteReturn {
        #[arg(long)]
        session: String,
        #[arg(long)]
        epoch: u64,
    },

    /// Internal: fence and export an entire coordinated migration.
    #[command(hide = true)]
    GroupExport {
        #[arg(long)]
        coordinator: String,
        #[arg(long)]
        epoch: u64,
        #[arg(long)]
        transfer: String,
    },

    /// Internal: acknowledge a durable local group return.
    #[command(hide = true)]
    GroupCompleteReturn {
        #[arg(long)]
        coordinator: String,
        #[arg(long)]
        epoch: u64,
        #[arg(long)]
        transfer: String,
    },

    /// Internal: restore cloud ownership after a rejected credential return.
    #[command(hide = true)]
    CancelReturn {
        #[arg(long)]
        session: String,
        #[arg(long)]
        epoch: u64,
    },
}

#[derive(clap::ValueEnum, Debug, Clone, Copy)]
pub(crate) enum CloudMachineAction {
    Status,
    Wake,
    Stop,
    /// Internal: prepare local managed SSH credentials without contacting cloud.
    #[value(hide = true)]
    PrepareSsh,
}

#[derive(Parser, Debug, Clone, Default)]
pub(crate) struct CloudMoveTarget {
    /// SSH host alias for the cloud machine. Defaults to $JCODE_CLOUD_HOST,
    /// else your subscription's managed Jcode Cloud machine (`jcode-cloud`).
    /// `cloud:<name>` picks a machine registered with a self-hosted control plane.
    #[arg(long)]
    pub(crate) host: Option<String>,
    /// Remote jcode binary (name or path). Defaults to `jcode`.
    #[arg(long)]
    pub(crate) remote_binary: Option<String>,
    /// Local command used in place of `ssh <host>` (for tests and custom
    /// transports). Receives the remote shell command as its final argument.
    /// Also read from $JCODE_CLOUD_TRANSPORT.
    #[arg(long, hide = true)]
    pub(crate) transport: Option<String>,
}
