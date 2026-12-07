//! `[terminal]` spawning, lifecycle hooks and the auto-review/judge toggles.

use serde::{Deserialize, Serialize};

/// Terminal window/pane spawning configuration.
///
/// Without a `spawn_hook`, Unix clients inside tmux are opened in a right-side
/// pane by the built-in launcher. `JCODE_TERMINAL` explicitly selects a terminal
/// emulator instead.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct TerminalConfig {
    /// External command that takes over headed session spawns (new terminal
    /// windows for swarm agents, resume-in-new-terminal, self-dev, restarts).
    ///
    /// When set, jcode runs `<spawn_hook> <jcode-binary> <args...>` instead of
    /// opening a terminal emulator itself, with `JCODE_SPAWN_*` metadata env
    /// vars describing the spawn (kind, session id, title, cwd, full command).
    /// This lets multiplexers and wrappers (tmux, kitty remote, zellij, herd
    /// runners, window managers) decide where and how the session appears.
    ///
    /// Example: `spawn_hook = "tmux new-window"` opens each headed spawn as a
    /// tmux window in the current server. If the hook fails to launch, jcode
    /// falls back to its built-in terminal detection.
    ///
    /// Env override: `JCODE_SPAWN_HOOK` (set empty to disable a config hook).
    pub spawn_hook: Option<String>,
    /// External command used to focus/raise an existing session window.
    ///
    /// When set, jcode runs the hook (instead of wmctrl/xdotool) whenever it
    /// wants to bring a session's window to the foreground, with
    /// `JCODE_FOCUS_SESSION_ID` and `JCODE_FOCUS_TITLE` env vars. Pair this
    /// with `spawn_hook` so wrappers that own placement (tmux, kitty remote,
    /// herd) also own focus (e.g. `tmux select-window`, Wayland compositor
    /// IPC like `niri msg`).
    ///
    /// Env override: `JCODE_FOCUS_HOOK` (set empty to disable a config hook).
    pub focus_hook: Option<String>,
    /// Terminal used by the macOS Cmd+; launch hotkey and in-app session spawns.
    ///
    /// One of: `ghostty`, `iterm2`, `wezterm`, `warp`, `alacritty`, `vscode`,
    /// `terminal` (Apple Terminal). When set, this is the source of truth for
    /// which terminal jcode launches into and is preferred over the legacy
    /// `~/.jcode/preferred_terminal.json` file. Re-run `jcode setup-hotkey`
    /// after changing it so the generated launcher script picks up the change.
    ///
    /// macOS only; ignored on other platforms.
    pub preferred: Option<String>,
}

/// Lifecycle hooks: external commands jcode runs at well-defined points.
///
/// Hook commands are parsed shell-style (quotes work) but executed directly,
/// with `JCODE_HOOK_*` env vars describing the event (`JCODE_HOOK_EVENT`,
/// `JCODE_HOOK_SESSION_ID`, `JCODE_HOOK_CWD`, event-specific fields, and a
/// `JCODE_HOOK_PAYLOAD` JSON mirror). Hook processes get
/// `JCODE_HOOKS_DISABLED=1` so nested jcode invocations don't recurse.
///
/// All hooks except `pre_tool` are observers: detached, fire-and-forget,
/// failures only logged. `pre_tool` is a gate: jcode waits for it and exit
/// code 2 blocks the tool call (stderr becomes the error shown to the model);
/// exit 0 allows; anything else fails open.
///
/// Each entry is a command string or a table `{ command = "...", tools =
/// ["bash"] }`. For tool events (`pre_tool_transform`, `pre_tool`,
/// `post_tool`, `post_tool_feedback`) a `tools` list limits the hook to the
/// tools it names, so it is not spawned for any other call. Other events
/// ignore it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookCommands(Vec<HookCommand>);

/// One hook command and the tools it runs for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookCommand {
    pub command: String,
    /// Tool names this hook runs for. Absent means every tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
}

impl HookCommand {
    /// Whether this hook runs for `tool`. A call that is not about a tool
    /// (`None`) runs every hook.
    pub fn runs_for(&self, tool: Option<&str>) -> bool {
        match (&self.tools, tool) {
            (Some(tools), Some(tool)) => tools.iter().any(|name| name.trim() == tool),
            _ => true,
        }
    }
}

impl From<String> for HookCommand {
    fn from(command: String) -> Self {
        Self {
            command,
            tools: None,
        }
    }
}

impl HookCommands {
    pub fn one(command: impl Into<String>) -> Self {
        Self(vec![HookCommand::from(command.into())])
    }

    pub fn many(commands: Vec<String>) -> Self {
        Self(commands.into_iter().map(HookCommand::from).collect())
    }

    /// The command lines that run for `tool`, in declaration order.
    pub fn for_tool<'a>(&'a self, tool: Option<&'a str>) -> impl Iterator<Item = &'a str> {
        self.0
            .iter()
            .filter(move |hook| hook.runs_for(tool))
            .map(|hook| hook.command.as_str())
    }

    pub fn first(&self) -> Option<&str> {
        self.0.first().map(|hook| hook.command.as_str())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum HookEntry {
    Plain(String),
    Matched(HookCommand),
}

impl From<HookEntry> for HookCommand {
    fn from(entry: HookEntry) -> Self {
        match entry {
            HookEntry::Plain(command) => command.into(),
            HookEntry::Matched(hook) => hook,
        }
    }
}

impl From<&HookCommand> for HookEntry {
    fn from(hook: &HookCommand) -> Self {
        match hook.tools {
            None => Self::Plain(hook.command.clone()),
            Some(_) => Self::Matched(hook.clone()),
        }
    }
}

impl Serialize for HookCommands {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        if let [command] = self.0.as_slice() {
            HookEntry::from(command).serialize(serializer)
        } else {
            self.0
                .iter()
                .map(HookEntry::from)
                .collect::<Vec<_>>()
                .serialize(serializer)
        }
    }
}

impl<'de> Deserialize<'de> for HookCommands {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum OneOrMany {
            One(HookEntry),
            Many(Vec<HookEntry>),
        }

        Ok(Self(match OneOrMany::deserialize(deserializer)? {
            OneOrMany::One(entry) => vec![entry.into()],
            OneOrMany::Many(entries) => entries.into_iter().map(Into::into).collect(),
        }))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HooksConfig {
    /// Synchronous input transformers run before each tool call. Each receives
    /// the tool input JSON on stdin and may print replacement JSON on stdout.
    /// Empty stdout or any failure leaves the input unchanged.
    pub pre_tool_transform: Option<HookCommands>,
    /// Max milliseconds to wait for each input transformer (default: 500).
    pub pre_tool_transform_timeout_ms: u64,
    /// Runs when an agent turn begins (after the user message is added and
    /// before the model starts generating). Fires before the first `pre_tool`,
    /// so integrations can detect that the agent is actively working even while
    /// it is only thinking/streaming text. Fields: MODEL, SOURCE
    /// ("chat"/"resume"/"ambient"). Env override: JCODE_HOOK_TURN_START.
    pub turn_start: Option<HookCommands>,
    /// Runs when an agent turn completes.
    /// Fields: STATUS ("ok"/"error"), DURATION_MS, MODEL, LAST_ASSISTANT_TEXT.
    /// Env override: JCODE_HOOK_TURN_END.
    pub turn_end: Option<HookCommands>,
    /// Runs when a session becomes active (created or resumed).
    /// Fields: SOURCE ("create"/"resume").
    /// Env override: JCODE_HOOK_SESSION_START.
    pub session_start: Option<HookCommands>,
    /// Runs when a session closes normally.
    /// Env override: JCODE_HOOK_SESSION_END.
    pub session_end: Option<HookCommands>,
    /// Gate hook before each tool call. Receives TOOL_NAME and the tool input
    /// JSON on stdin (also truncated in TOOL_INPUT). Exit 0 allows, exit 2
    /// blocks (stderr is fed back to the model), anything else fails open.
    /// Env override: JCODE_HOOK_PRE_TOOL.
    pub pre_tool: Option<HookCommands>,
    /// Runs after each tool call completes.
    /// Fields: TOOL_NAME, TOOL_CALL_ID, TOOL_INPUT, TOUCHED_PATHS, STATUS
    /// ("ok"/"error"), DURATION_MS, OUTPUT_BYTES, ERROR.
    /// Env override: JCODE_HOOK_POST_TOOL.
    pub post_tool: Option<HookCommands>,
    /// Synchronous hook after each successful tool call. Same fields as
    /// post_tool, tool input JSON on stdin. Its stdout is appended to the tool
    /// result the model sees (e.g. linter output for edited files).
    /// Env override: JCODE_HOOK_POST_TOOL_FEEDBACK.
    pub post_tool_feedback: Option<HookCommands>,
    /// Max milliseconds to wait for each post_tool_feedback hook (default:
    /// 10000). Env override: JCODE_HOOK_POST_TOOL_FEEDBACK_TIMEOUT_MS.
    pub post_tool_feedback_timeout_ms: u64,
    /// Max milliseconds to wait for the pre_tool gate before failing open
    /// (default: 5000). Env override: JCODE_HOOK_PRE_TOOL_TIMEOUT_MS.
    pub pre_tool_timeout_ms: u64,
}

impl Default for HooksConfig {
    fn default() -> Self {
        Self {
            pre_tool_transform: None,
            pre_tool_transform_timeout_ms: 500,
            turn_start: None,
            turn_end: None,
            session_start: None,
            session_end: None,
            pre_tool: None,
            post_tool: None,
            post_tool_feedback: None,
            post_tool_feedback_timeout_ms: 10_000,
            pre_tool_timeout_ms: 5000,
        }
    }
}

/// Automatic end-of-turn code review configuration.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AutoReviewConfig {
    /// Enable autoreview by default for new/resumed sessions (default: false)
    pub enabled: bool,
    /// Optional model override for autoreview reviewer sessions.
    pub model: Option<String>,
}

/// Automatic end-of-turn execution judging configuration.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AutoJudgeConfig {
    /// Enable autojudge by default for new/resumed sessions (default: false)
    pub enabled: bool,
    /// Optional model override for autojudge sessions.
    pub model: Option<String>,
}
