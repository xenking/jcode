use super::*;

impl Config {
    /// The commented config template written by [`Self::create_default_config_file`].
    ///
    /// Exposed separately so tests can check that the template we ship actually
    /// parses and documents the options it claims to.
    pub fn default_config_file_contents() -> String {
        let default_content = r##"# jcode configuration file
# Location: ~/.jcode/config.toml
#
# Environment variables override these settings.
# Run `/config` in jcode to see current settings.

[cloud]
# Scoped local resource access after handoff, in seconds (default: 24 hours).
# Set to 0 to disable. Disconnecting or switching sessions still revokes access.
local_access_seconds = 86400

[keybindings]
# Scroll keys (vim-style by default)
# Supports: ctrl, alt, shift modifiers + any key
# Examples: "ctrl+k", "alt+j", "ctrl+shift+up", "pageup"
scroll_up = "ctrl+k"
scroll_down = "ctrl+j"
scroll_page_up = "alt+u"
scroll_page_down = "alt+d"

# Model switching
model_switch_next = "ctrl+tab"
model_switch_prev = "ctrl+shift+tab"

# Reasoning effort switching (OpenAI models)
# Defaults: cmd+right / cmd+left on macOS, alt+right / alt+left elsewhere.
# Alt/Option+Left/Right move by word in the input box.
effort_increase = "@EFFORT_INCREASE@"
effort_decrease = "@EFFORT_DECREASE@"

# Speed tier switching: Standard -> Fast -> Ultrafast (OpenAI), Fast on/off elsewhere.
# Ctrl/Cmd+Up/Down still recall prompt history.
speed_increase = "alt+up"
speed_decrease = "alt+down"

# Centered mode toggle key
centered_toggle = "alt+c"

# Jump between user prompts
# Ctrl+1..4 resizes the pinned side panel to 25/50/75/100%.
# Ctrl+5..9 jumps by recency rank (5 = 5th most recent).
scroll_prompt_up = "ctrl+["
scroll_prompt_down = "ctrl+]"

# Scroll bookmark toggle (stash position, jump to bottom, press again to return)
scroll_bookmark = "ctrl+g"

# Auto-poke toggle. Set "" to disable.
auto_poke_toggle = "ctrl+p"

# Optional fallback scroll bindings (useful on macOS terminals that forward Command)
# Leave unset by default; on macOS Cmd+K / Cmd+J move up / down by prompt instead.
scroll_up_fallback = ""
scroll_down_fallback = ""

# Workspace navigation (Niri-style)
# Comma-separate multiple bindings to add aliases.
workspace_left = "alt+h"
workspace_down = "alt+j"
workspace_up = "alt+k"
workspace_right = "alt+l"

# Pane / mode toggles
side_panel_toggle = "alt+m"
copy_selection_toggle = "alt+y"
diagram_pane_toggle = "alt+t"
diagram_pane_visibility_toggle = "alt+shift+m"
typing_scroll_lock_toggle = "alt+s"
# Cycle the diff display mode (unbound by default; /diff does the same).
diff_mode_cycle = ""
# Show the git commit log of the project you are in.
commit_log = "alt+g"
info_widget_toggle = "alt+i"
# Focus the inline swarm panel (list of agents this session manages). Press
# again to cycle agents. While focused: alt+↑/↓ select, alt+o pops the agent
# out to a new terminal, esc exits. Plain typing still goes to the chat input.
# Active only with agents.swarm_spawn_mode = "inline".
swarm_panel_focus = "alt+n"

# Spawn a fresh jcode session in a new terminal window, reusing the current
# session's working directory. Companion to the system-wide launch hotkeys.
# Only an explicit `jcode setup-hotkey` installs these three global launch hotkeys
# (macOS, Linux niri/Hyprland/sway/i3, Windows). The Cmd modifier maps to Super on
# Linux and Alt on Windows. Windows also adds the physical Copilot key:
#   Cmd+;        new jcode in your home directory
#   Cmd+'        new jcode in your last project directory
#   Cmd+Shift+'  new jcode self-dev session (last jcode repo)
# Default: Cmd+Shift+; on macOS, Alt+Shift+; elsewhere. Set "" to disable.
# Note: some macOS terminals intercept Cmd combos; if so, pick another binding.
# new_terminal = "cmd+shift+;"

# Open the /resume session picker.
# Default: Cmd+B on macOS, Alt+R on Windows/Linux. Set "" to disable.
# open_resume = "cmd+b"

# Built-in voice input: press to record, press again to send the transcript.
# Esc cancels. Needs a Nari API key (NARI_API_KEY or ~/.config/jcode/nari.env).
# Default: Ctrl+Space. Set "" to disable.
# voice_input = "ctrl+space"

# /resume picker Enter behavior. Options: "current-terminal" or "new-terminal".
# By default Enter resumes in this terminal; Ctrl+Enter performs the alternate action.
session_picker_enter = "current-terminal"

[jarvis.speech]
# Optional external OpenAI-compatible speech endpoint used by `jcode --jarvis`.
# POST {model, voice, input, response_format: "wav"}; returns audio/wav.
# Model and voice installation belong to the service, never the Jcode repo.
# Overrides: JCODE_JARVIS_SPEECH_ENDPOINT. Omit endpoint to use local eSpeak.
# endpoint = "http://127.0.0.1:8765/v1/audio/speech"
# model = "piper-jarvis"
# voice = "jarvis"
# api_key_env = "MY_SPEECH_API_KEY"

# Experimental `jcode --jarvis-always-on` uses local voice detection, Nari,
# and a single-shot Jev request gate. Settings alone never open the microphone.
# [jarvis.listening]
# max_agent_turns_per_hour = 0 # 0 disables the agent-turn cap
# action_probability = 0.5  # 0.5..1; Fn tap sends recent speech without the gate
# trigger_sound = "/usr/share/sounds/freedesktop/stereo/message-new-instant.oga"  # "" = silent
# warm_nari = false  # keep one idle Nari connection ready (no audio sent while idle)

[dictation]
# External speech-to-text command.
# The command should record/transcribe speech and print the final transcript to stdout.
# You can include any tool-specific flags here too, for example a grammar target.
# Examples:
# command = "~/.local/bin/my-whisper-script"
# command = "~/.local/bin/my-whisper-script --grammar-target code"
command = ""

# How to apply the transcript inside jcode: insert|append|replace|send
# insert (the default) puts the words at the composer caret so you can edit
# and send them yourself. send submits the transcript as a prompt immediately.
mode = "insert"

# Optional in-app hotkey to trigger dictation. Set to "off" to disable.
# Example: "alt+;"
key = "off"

# Max seconds a dictation command may run (0 = no timeout). When the limit is
# reached the command is interrupted and any transcript it already printed is
# still used.
timeout_secs = 300

# Built-in voice backend: auto|nari|soniox|elevenlabs|subscription|command.
# soniox reads SONIOX_API_KEY or <jcode config dir>/soniox.env.
# elevenlabs reads ELEVENLABS_API_KEY or <jcode config dir>/elevenlabs.env.
# auto chooses Nari or Soniox if a key is present.
# backend = "auto"
# Optional streaming WebSocket URL override for nari/soniox.
# base_url = ""
# Speech model for the selected backend, for example "stt-rt-v6" for soniox.
# Empty uses the backend's default. Long dictation renews the provider session
# automatically, so there is no recording time limit to configure.
# model = ""

# Extra names or terms to help built-in voice transcription recognize them.
# Jcode's own product names are always included.
# vocabulary = ["Kubernetes", "Alice Zhang"]

# Microphone recorder for built-in voice input (keybindings.voice_input).
# Empty auto-detects pw-record, parecord, arecord, rec (SoX), or ffmpeg.
# A custom command must print raw mono 16 kHz signed 16-bit little-endian PCM.
# recorder = "arecord -q -t raw -f S16_LE -r 16000 -c 1 -"

# Copilot-key push-to-talk in `jcode companion` (Linux). List keyboard evdev
# nodes to watch, e.g. ["/dev/input/by-id/usb-Foo-event-kbd"]. Holding the key
# while a Jcode terminal is focused sends the transcript to that session, even
# without Jcode Desktop. Empty falls back to the keyboards picked in Jcode
# Desktop ([desktop.voice] global_devices), and disables it if there are none.
# global_devices = []

# Show live voice input inside the input box: a waveform row above the prompt
# and the transcript streaming in as ghost text. false uses the status line.
# composer_preview = true

[display]
# Diff display mode: "off", "inline" (default), "full-inline", or "file"
diff_mode = "inline"

# Center all content by default (default: false)
centered = false

# Pin read images to a side pane (default: true)
pin_images = true

# Pinned todo header: "full" (default), "minimal" (one line), or "hidden".
# /todos pin cycles modes. The legacy pin_todos = false overrides this setting.
# todo_header = "full"

# Queue mode: wait until assistant is done before sending next message
queue_mode = false

# Automatically reload the remote server when a newer server binary is detected (default: true)
auto_server_reload = true

# Capture mouse events (enables scroll wheel; disables terminal text selection)
mouse_capture = true

# Enable debug socket for external control/testing (default: true)
debug_socket = true

# Render emoji in terminal-facing TUI and CLI output (default: true).
# Set false here or set JCODE_NO_EMOJI=1 for ASCII fallbacks.
emoji = true

# Usage percentage wording: "left" (default) or "used".
usage_display = "left"

# Show thinking/reasoning content (default: true)
show_thinking = true

# How to display reasoning/thinking content: "off", "full", or "current".
#   off     - never show reasoning
#   full    - keep every reasoning trace in the transcript
#   current - show only the current turn's thinking (anchored in place while
#             reading, cleared on the next prompt and omitted on reload)
# When unset, falls back to show_thinking (true => full, false => off).
reasoning_display = "full"

# Markdown spacing style: "compact" (chat/TUI) or "document" (docs-like)
# markdown_spacing = "compact"

# Append destinations after Markdown link labels, e.g. label (https://example.com).
# Link labels remain visible and styled when disabled (default: false).
# show_link_urls = false

# LaTeX rendering: "none" (show source), "unicode" (terminal text), or "image" (typeset PNG, default).
# Image mode uses `latex` + `dvipng`, or `pdflatex` + `pdftocairo` as a fallback.
# When neither toolchain is available, formulas fall back to Unicode.
latex_rendering = "image"

# Show idle animation before first prompt (default: false)
idle_animation = false

# Briefly animate a user prompt line when it enters the viewport (default: true)
prompt_entry_animation = true

# Render swarm/file-activity notifications in a compact single-line form
# instead of the full multi-line card with diff preview (default: false)
# compact_notifications = false

# Show the full agentgrep tool output inline in the transcript instead of just
# the one-line summary (default: false). Useful when you want to read search
# results directly in the chat.
# show_agentgrep_output = false

# Show up to the last three non-empty lines of bash output beneath the tool
# summary (default: false).
# show_bash_output = false

# Show the dimmed technical detail (command, file path, args) next to the
# model-provided intent on tool rows (default: false). When false, tool rows
# with an intent show just the intent; rows without an intent still show the
# technical detail.
# tool_call_details = false

# Occasionally surface a "learn this keybinding" nudge (in a distinct color)
# when you keep doing something the slow way (e.g. /resume) instead of using
# its configured shortcut. Set false to disable all such hints (default: true).
# keybinding_hints = true

# Active sessions manager: pressing Left arrow on an empty input opens a
# picker scoped to live (open) sessions, showing which are still working on a
# response and which are ready for input (default: false). The /active
# command is always available regardless of this setting.
# active_sessions_manager = false

# Include transcripts from other agent CLIs (Claude Code, Codex, Pi, OpenCode,
# Cursor) in the session picker so they can be resumed or imported
# (default: true). Set false to list only jcode's own sessions.
# external_sessions = true

# Open /resume filtered to sessions from the current project (same directory,
# subdirectories, and sibling git worktrees) when that project has sessions
# (default: false). Resume is global by default. Press `s` to cycle filters.
# resume_project_scope = false

# Highlight just-closed sessions and put them first in Resume for this many
# seconds (default: 30). Set 0 to disable. Uses the final client socket closing,
# not the last message time. Reattaching clears it. Explicit detach/switch and
# server reload are excluded. Applies to local native sessions, including a
# disconnected SDK client, since the server cannot observe OS windows directly.
# resume_recent_close_seconds = 30

# What Resume does when the picked session is already open in another local
# jcode window (default: "off"). Linux only.
#   "off":     attach a second client, leave the other window alone
#   "move":    bring the existing window to the current workspace and focus it
#              (niri). Falls back to "replace" when the window cannot be moved.
#   "replace": resume as usual and close the other window's client
# resume_open_elsewhere = "off"

# Which time Resume shows as "x ago" and sorts by (default: "message").
#   "message":  newest message of any role (prompts, replies, tool results)
#   "activity": newest of the last message and the last open/resume
#   "opened":   last time the session was opened, resumed, or attached
#   "created":  when the session was created
# resume_time = "message"

# Disable specific animation variants by name.
# Examples: ["donut"] or ["donut", "orbit_rings"]
# Legacy aliases such as "three_rings" and "gyroscope" are still accepted.
# disabled_animations = []

# Performance tier: auto/full/reduced/minimal (default: auto)
# auto = detect system load, memory, terminal type, SSH, and apply extra caps for WSL/Windows Terminal
# full = all animations enabled
# reduced = skip idle animations, keep spinners
# minimal = disable all animations, slower redraw rate
# performance = "auto"

# Animation FPS (idle animation): 1-120 (default: 60)
# Runtime policy may cap this lower on slower environments such as WSL/Windows Terminal.
# animation_fps = 60

# Active redraw FPS (processing, streaming, spinners): 1-120 (default: 60)
# Runtime policy may cap this lower on slower environments such as WSL/Windows Terminal.
# redraw_fps = 60

# Label shown for the Alt/Option modifier in copy badges.
# Empty = auto ("⌥" on macOS, "Alt" elsewhere). Examples: "Option", "Alt", "⌥".
# copy_badge_alt_label = ""

# Color theme: "auto" (query the terminal background), "dark", "light",
# or "monokai-pro-ristretto".
# Auto follows light/dark changes during the session (refreshes every 5 seconds).
# theme = "auto"

# Per-role color overrides. Every color the TUI renders is configurable: the
# named roles below are substituted directly, and the ad hoc shades individual
# widgets use follow whichever role they belong to.
#
# Easiest path: run `/colors generate #8ab4f8` to derive a whole harmonious
# palette from one color you like, then `/colors harmony` to score it and see
# exactly what to fix. `/colors` lists every role, and `/colors export` prints
# this section for you.
#
# The values below are the complete built-in default palette. Uncomment the
# section and edit any line to change that role.
#
# [display.colors]
# user = "#8ab4f8"
# ai = "#81c784"
# tool = "#787878"
# file_link = "#b4c8ff"
# dim = "#505050"
# accent = "#ba8bff"
# system = "#ffaadc"
# queued = "#ffc107"
# asap = "#6ed2ff"
# pending = "#8c8c8c"
# user_text = "#f5f5ff"
# user_bg = "#232832"
# ai_text = "#dcdcd7"
# header_icon = "#78d2e6"
# header_name = "#bed2eb"
# header_session = "#ffffff"
# success = "#64c864"
# warning = "#ffc864"
# error = "#ff6464"
# info = "#8cb4ff"
# border = "#64646e"
# selection_bg = "#3c3c50"

[features]
# Check for new releases during startup and show an "update available" notice.
# Nothing is downloaded or installed until you run `jcode update` (or opt in
# with --auto-update). Set to false for the persistent equivalent of passing
# --no-update on every invocation.
check_updates = true
# Memory: retrieval + extraction sidecar features
memory = true
# Swarm: multi-session coordination features
swarm = true
# Mermaid: render Mermaid code blocks and tell the model that diagrams are supported
mermaid = true
# Auto-poke: automatically nudge the model to continue when it stops with
# incomplete todos. /poke on and /poke off still override this per session.
auto_poke = true
# Remind the model to start a todo plan when working without one.
todo_reminders = true
# Optional automatic todo quality reviews (confidence, ownership, long-session,
# and aggregate weak-point checks). Disabled by default.
# Requires auto-poke. Does not control the display-only completion report.
todo_gate_digest = false
# Show which disabled end-of-turn gates would have fired in completion reports.
# Display only. Does not enable gates or follow-up turns.
todo_gate_diagnostics = false
# Inject timestamps into user messages and tool results sent to the model
message_timestamps = true
# Keep recalled memory in the model's session history until compaction.
# Set false to send it only in the current request.
# persist_memory_injections = true
# Show an in-chat warning when a request misses the KV cache for a harness-caused
# (avoidable) reason: system prompt, tool set, or message prefix changed. These
# should essentially never happen and indicate a prefix-cache bug.
kv_cache_miss_notices = true
# Code Mode: a `codemode` tool where the model writes a JS program that calls
# jcode and MCP tools as typed async functions. See docs/CODEMODE.md.
# Env override: JCODE_CODEMODE=0
code_mode = true
# Update channel: "stable" (releases only) or "main" (latest commits on push)
# Set to "main" for bleeding edge updates every time code is pushed
update_channel = "stable"

[websearch]
# Use the model provider's own server-side search (Anthropic web_search on the
# first-party API, OpenAI Responses web_search) whenever the active
# provider/model supports it. Searches then run on the provider's side, so they
# work on servers where DuckDuckGo/Bing scraping is blocked and need no extra
# key. Providers without native search use the local engines below.
# Anthropic API keys are billed about $10 per 1,000 searches.
prefer_native = true
# Local websearch engine: "duckduckgo", "bing", "kagi", "searxng", "custom", or "native"
# ("native" forces prefer_native on and otherwise runs fallback_engines).
engine = "duckduckgo"
# Local engines to try on errors or empty results. Default falls back to keyless Bing HTML.
fallback_engines = ["bing"]
# Bring your own Bing Search API key for primary Bing searches. Prefer using an env var.
# Fallback Bing searches intentionally use keyless HTML search.
# bing_api_key_env = "JCODE_BING_API_KEY"
# bing_api_key = ""
# Bing market/region, for example "en-US" or "zh-CN".
bing_market = "en-US"
# Kagi Search API v1: set engine = "kagi" and prefer_native = false above.
# Export the API key in this variable. Kagi searches incur API charges.
# kagi_api_key_env = "KAGI_API_KEY"
# Set fallback_engines = [] above to keep queries from reaching other backends.
# Setup and API behavior: docs/kagi-web-search.md
# SearXNG instance for the "searxng" engine. On some hosts (commonly Linux),
# DuckDuckGo and Bing block scraped requests via TLS fingerprinting / IP
# reputation and return an anti-bot page with no results. Pointing at a SearXNG
# instance (self-hosted or trusted public) with the JSON format enabled avoids
# this. Configure here or via the JCODE_SEARXNG_URL environment variable, then
# set engine = "searxng" or add it to fallback_engines.
# searxng_url = "https://searx.example.org"
# Native search options (prefer_native):
# Max provider searches per request (Anthropic only). Caps spend. 0 = no cap.
# native_max_uses = 5
# Restrict results to these domains (Anthropic and OpenAI), or block domains
# (Anthropic only). Set one list, not both.
# native_allowed_domains = ["docs.rs", "developer.mozilla.org"]
# native_blocked_domains = ["example.com"]
# Anthropic tool version. "web_search_20260209" and newer are sent with
# allowed_callers = ["direct"].
# native_anthropic_tool_version = "web_search_20250305"

# Custom HTTP JSON search: set engine = "custom" and prefer_native = false above.
# Set fallback_engines = [] above if private queries must not reach Bing on failure.
# See docs/custom-web-search.md for GET/POST, authentication and JSON pointers.
# [websearch.custom]
# endpoint = "https://search.example.org/api"
# method = "GET"
# query_param = "q"
# count_param = "count" # optional; omit to send no count parameter
# params = { format = "json" }
# headers = { Accept = "application/json" }
# header_env = { Authorization = "SEARCH_AUTH" } # complete value, e.g. Bearer ...
# results_pointer = "/results"
# title_pointer = "/title"
# url_pointer = "/url"
# snippet_pointer = "/snippet"

[tools]
# Opt into Jev browser handoff. Default off, direct browser actions still work.
# Env override: JCODE_BROWSER_HANDOFF=1 to enable.
browser_handoff = false
# Automatically hand long-running tool calls to the background after this many
# milliseconds. Default: 3000 (3 seconds). Set 0 to disable automatic handoff.
# Applies to streaming, nonstreaming, and SDK calls. bg wait stays foreground.
# This does not kill tools or change their own execution timeouts.
auto_background_timeout_ms = 3000
# Controls which built-in tools are sent to the model.
# Profiles: "full" (default), "minimal"/"lite", or "none".
# "acp" is a legacy name for "full".
# minimal keeps core coding tools only: bash, read, write, edit, multiedit,
# apply_patch, patch, agentgrep, glob, grep, and ls.
profile = "full"
# Explicit allow-list. When non-empty, only these tools are exposed.
# enabled = ["bash", "read", "write", "apply_patch", "agentgrep", "ls"]
# All built-in tools, including gmail, are exposed by the full profile.
# Use enabled = ["*"] to explicitly select the unrestricted full toolset.
# Hide selected tools after applying the profile/allow-list.
# disabled = ["browser", "gmail", "swarm"]
# Disable all built-in tools unless enabled is set.
disable_base_tools = false
# MCP tool exposure. "auto" never changes the cached tool list when MCP
# servers connect, reconnect, or register late, so the provider prompt cache
# survives: Claude and OpenAI (gpt-5.4+) load MCP tools natively as deferred
# definitions; other providers use mcp action=search/call and learn
# new tools' schemas from the transcript. "deferred" behaves like "auto".
# "on-demand" always uses mcp action=search/call without advertising
# per-server definitions, even when native deferred loading is supported.
# "eager" sends every server tool definition in the tool list; adding a
# server mid-session then invalidates the whole prompt cache.
# Env overrides: JCODE_MCP_TOOLS. mcp_tools_token_threshold is ignored and
# kept only so existing configs still parse.
mcp_tools = "auto"
mcp_tools_token_threshold = 8000
# Codemode is enabled by default. Adds a `codemode` tool that runs
# model-written JavaScript in an embedded QuickJS sandbox. Scripts call any
# other tool (including MCP tools) via `await tools.<name>(args)`, chain and
# parallelize calls, and keep intermediate results out of the conversation.
# Env override: JCODE_CODEMODE=0 to disable.
codemode = true
# Offer the `user_response` tool, which shows an answer as a Desktop card.
# Off by default. A change applies to new sessions and after a compaction.
# Env override: JCODE_USER_RESPONSE=1 to enable.
user_response = false

[compaction]
# Reactive uses fixed thresholds. Proactive predicts future growth.
mode = "reactive"
# Reactive starts at either threshold, whichever is reached first.
# Zero disables the absolute token threshold.
# An explicit token threshold also selects this policy for OpenAI native auto.
reactive_threshold = 0.80
reactive_threshold_tokens = 400000
# Proactive/semantic checks become eligible at either floor, whichever is
# reached first. This permits prediction, not unconditional compaction.
proactive_floor = 0.40
proactive_floor_tokens = 150000
# Set proactive_floor_tokens = 0 to use only the percentage floor.
# Shake: LLM-free elision of stale large tool outputs/code blocks, run only
# before LLM compaction, after the prompt cache TTL expired, or on overflow.
# Env override: JCODE_COMPACTION_SHAKE=1.
shake = false
# shake_protect_tokens = 16384
# shake_min_region_tokens = 400
# shake_min_savings_tokens = 4096
# shake_code_blocks = true
# shake_cache_expiry = true
# Per-provider and per-model overrides merge over this section for the active
# session model (model beats provider beats global). Any [compaction] key works.
# Model keys match the bare id; route prefixes like "openai-api:" are ignored.
# [compaction.providers.openai]
# max_context_tokens = 272000
# [compaction.models."claude-opus-5-5"]
# reactive_threshold_tokens = 500000

[acp]
# Agent Client Protocol adapter compatibility profile: standard, extended, or full.
# standard emits only spec-compatible ACP messages.
# extended/full additionally emit ignorable _jcode/* extension notifications.
profile = "standard"
# Tool profile requested when `jcode acp` starts the daemon itself.
# Existing daemons keep their current server-wide tool config.
# ACP clients get the same tools as the TUI. Use "minimal" to cut them down.
tool_profile = "full"

[provider]
# Default model (optional, uses provider default if not set)
# Set via /model picker with Ctrl+B to save as default
# default_model = "claude-opus-5-5"
# Default provider (optional: claude|anthropic-api|openai|openai-api|copilot|openrouter|...)
# When set, this provider is preferred on startup if available.
#   claude        = Claude via OAuth/subscription (token in ~/.jcode/auth.json)
#   anthropic-api = Claude via direct Anthropic API key (ANTHROPIC_API_KEY env
#                   or ~/.config/jcode/anthropic.env). API-key mode does NOT fall
#                   back to OAuth; configure the key first.
# `claude` and `anthropic-api` are distinct providers with distinct credentials.
# See docs/AUTH_CREDENTIAL_SOURCES.md for where each credential lives.
# default_provider = "copilot"
# OpenAI defaults to persistent where supported, otherwise low when available.
# Override with none|minimal|low|medium|high|xhigh|max|persistent.
# openai_reasoning_effort = "low"
# Anthropic reasoning effort for Claude reasoning models (none|low|medium|high|xhigh|max)
# xhigh needs Opus 4.7/4.8 or Fable 5; max needs an output_config effort model (Opus/Sonnet 4.6+).
# Defaults to low when unset.
anthropic_reasoning_effort = "low"
# OpenAI transport mode (auto|websocket|https)
# openai_transport = "auto"
# OpenAI service tier override (priority|ultrafast|flex|off)
# Ultrafast is opt-in, costs more, and requires a supported model/account.
# See docs/OPENAI_ULTRAFAST.md for API and Codex restrictions.
# Defaults to `priority` to match Codex /fast behavior for OpenAI OAuth
# (higher speed, higher usage). Set to "off" (or "standard") to disable.
openai_service_tier = "priority"
# Preserve provider-native reasoning/thinking for future-turn context when supported.
# Applies to OpenRouter, Anthropic, and OpenAI native reasoning replay. Display is separate.
preserve_reasoning_context = true
# Cross-provider failover when the same prompt would be resent elsewhere.
# countdown = 3-second countdown before retrying on another provider; press Esc to cancel (default)
# manual = show a notice and let you switch yourself
# cross_provider_failover = "manual"
# Case-insensitive model-ID substrings (optional * wildcard) excluded from all
# automatic failover, including worker fallbacks. Explicit /model and spawn
# choices remain available. Set [] to disable exclusions. Default: ["opus"].
# failover_excluded_models = ["opus"]
# Switch immediately only for definitive usage exhaustion (default: true).
# False preserves the countdown. Manual mode always disables automatic switching.
exhausted_usage_immediate_failover = true
# Retry short recoverable Anthropic throttles on the same account (default: true).
# False yields immediately to the account router when other pool members exist.
anthropic_retry_recoverable_rate_limits = true
# Try another account on the same provider before switching providers (default: true)
# same_provider_account_failover = false
# Automatically spend earned OpenAI banked resets at an exhausted weekly limit.
# Retries the waiting request automatically. Never buys credits. Default: true.
# Set false to disable automatic redemption.
# openai_auto_banked_reset = false
# Opt in separately to earned Anthropic Fable weekly resets. Never buys credits.
# anthropic_auto_fable_reset = true
# Preserve earned resets while another approved pool route is ready (default: true).
# Set false to redeem before account/provider failover instead.
# auto_reset_only_when_no_routes = true
# When automatic resets fire: "blocked_wait_over" (default) spends one only
# while blocked and the window reset is more than auto_reset_min_wait_minutes
# away. "exhausted" spends one as soon as a window hits 100%.
# auto_reset_trigger = "blocked_wait_over"
# auto_reset_min_wait_minutes = 10
# Optional: try routes below this priority first, then an earned reset, then remaining routes.
# auto_reset_before_priority = 4
cross_provider_failover = "countdown"
# Copilot premium mode: "normal" (default), "one" (first msg only), "zero" (all free)
# Set to "zero" if you have premium Copilot and want free requests
# copilot_premium = "zero"
# Only list these providers in the /model picker (issue #460). Entries match
# provider labels ("openai", "anthropic", "copilot", "openrouter", ...), route
# api methods ("claude-oauth", "openai-compatible:myprofile"), or bare
# openai-compatible profile ids ("myprofile"). The active model's routes always
# stay visible. Unset or empty = show everything.
# model_picker_providers = ["myprofile", "openrouter"]
# Max seconds to wait for streaming data before timing out a request with no
# data received. Raise this for slow reasoning models (e.g. DeepSeek) that think
# silently for minutes before emitting tokens. Default: 180.
# Applies to every streaming provider path (OpenAI native, Anthropic, Copilot,
# OpenRouter/OpenAI-compatible). The TUI's client-side stall guard also extends
# to match this value. Also overridable per-launch via JCODE_STREAM_IDLE_TIMEOUT_SECS.
# This is the base budget: high reasoning efforts scale it up automatically
# (high 2x, xhigh 3x, max/swarm 4x) since they think silently for much longer.
# stream_idle_timeout_secs = 600
# Maximum attempts for transient 429/5xx/network failures, including the first
# request. Retries honor Retry-After and use capped exponential backoff.
# Env overrides: JCODE_MAX_RETRIES, JCODE_RETRY_BACKOFF_CAP_SECS.
# max_retries = 8
# retry_backoff_cap_secs = 30
# Request-body compression. Every turn re-uploads the whole conversation; on a
# slow uplink compression cuts that upload 2-4x and lowers time-to-first-token.
# "auto" measures your upload speed passively and compresses only when it is
# predicted to be faster. "always" compresses every eligible request over 32 KB.
# "off" never compresses. Only endpoints verified to accept it are affected:
# gzip for Anthropic and ChatGPT (HTTPS), zstd for the OpenAI API, and
# WebSocket permessage-deflate for ChatGPT/OpenAI Responses sockets.
# Env override: JCODE_REQUEST_COMPRESSION.
# request_compression = "auto"

[server]
# Who executes autonomous wake requests from background completion/stall,
# swarm await completion, and communication delivery.
# "internal" starts or interrupts turns in the daemon (default).
# "external" emits typed wake_requested events for an operator to handle and
# never starts a turn or injects into a running turn.
# Env override: JCODE_WAKE_MODE
wake_mode = "internal"
# Keep finished background tasks this many days (0 disables cleanup).
# background_task_retention_days = 7
# Batch automatic reminders per session on this interval (minutes). Set to 0 to disable.
# reminder_interval_minutes = 15
# reminder_backstop_minutes = 120

[agents]
# Swarm root settings and defaults for helper agents (workers, subagents, sidecars).
# All keys are optional; the values below are the built-in defaults.
#
# Default model for spawned swarm/subagent sessions.
# Leave unset (or "inherit"/"coordinator") so workers inherit the model of the
# session that spawned them. Set a concrete model to change the worker default.
# Env override: JCODE_SWARM_MODEL
# swarm_model = "inherit"
#
# Ordered fallbacks used when swarm_model's route is not logged in (no
# available route in the coordinator's catalog). First available wins.
# swarm_model_fallbacks = ["openai:gpt-6.1-terra", "claude:claude-sonnet-4-6"]
#
# Agent-selected worker models are disabled by default, even if an allowlist exists.
# Enable explicitly and list exact model/route strings to permit selection.
# A bare model does not authorize a provider-prefixed route (or vice versa).
swarm_model_selection = false
swarm_model_allowlist = []
# Example opt-in:
# swarm_model_selection = true
# swarm_model_allowlist = ["openai:gpt-5.5", "claude:claude-sonnet-4-6"]
#
# Hard worker allowlist. When non-empty, a spawned worker may only run on these
# exact model/route strings: an agent asking for anything else is rejected with
# the list, and worker failover never steps outside it. Every worker turn checks
# its current route too, so a worker that something moved outside the list
# (account failover, an older session) stops with an error instead of spending.
# Omit the model on spawn to use swarm_model. Leave empty to trust swarm_model
# and its fallbacks. User-started sessions are never restricted by this list.
spawn_allowed_models = []
# Example: cheap primary, Claude fallbacks, never fable/astra or other routes.
# spawn_allowed_models = ["opencode-go:deepseek-v4.1-flash", "claude:claude-sonnet-5-5", "claude:claude-opus-5-5"]
#
# Reasoning effort for spawned swarm workers ("low", "medium", "high", ...).
# Agents cannot choose worker effort through the swarm tool. Unset = "low".
# Env override: JCODE_SWARM_EFFORT
# swarm_effort = "low"
# Optional per-route worker effort ceilings. An absent entry leaves the model's
# supported levels unrestricted. Applies on spawn, model failover, and /effort.
swarm_effort_caps = {}
# Worker request speed, independent of effort. Accelerated workers need owner approval.
# swarm_speed = "standard"
# swarm_speed_caps = { "openai:gpt-5.5" = "standard" }
# swarm_effort_caps = { "openai:gpt-6.1-sol" = "xhigh" }
#
# Worker pool: the models workers may use and, per
# model, the reasoning efforts allowed on it. Keys are exact provider:model
# routes. A non-empty pool becomes the worker allowlist (spawn_allowed_models
# and swarm_model_allowlist). An empty list allows every effort. Any other
# effort moves to the nearest allowed level, preferring the next one up, on
# spawn, failover and /effort.
swarm_pool = {}
# [agents.swarm_pool]
# "claude:claude-sonnet-5-5" = ["high", "xhigh"]
# "claude:claude-opus-5-5" = ["medium", "high", "xhigh"]
# "opencode-go:deepseek-v4.1-flash" = []
#
# Root model reasoning while /effort swarm is selected. Independent of worker
# swarm_effort. Supported levels: none|minimal|low|medium|high|xhigh|max.
# Unset/invalid = low. Providers map unsupported levels to their supported range.
# Env override: JCODE_SWARM_ROOT_EFFORT
swarm_root_effort = "low"
#
# How swarm-created agents are spawned:
#   "inline"   - in-process (no window), shown as a live gallery viewport in the coordinator (default)
#   "visible"  - open a headed terminal window (alias: "headed")
#   "headless" - create the worker in-process with no terminal window
#   "auto"     - try visible first, fall back to headless if no window can open
# The swarm tool's per-call `spawn_mode` overrides this when set.
# Env override: JCODE_SWARM_SPAWN_MODE
swarm_spawn_mode = "inline"
#
# Max live swarm worker agents in one swarm (RAM-safety budget for spawning).
# Completed/stopped workers free their slots. 0 disables this guard and leaves
# only the absolute per-swarm hard cap of 1000.
# Env override: JCODE_SWARM_MAX_CONCURRENT_AGENTS
swarm_max_concurrent_agents = 32
#
# Stalled-worker watchdog. A running worker with no streamed tokens, tool
# events, or task heartbeats for this many seconds (and no tool currently
# executing) is flagged as stalled in swarm status and its coordinator is
# notified once. 0 disables it. Set swarm_stall_nudge = true to also send the
# worker a short nudge message.
# Env overrides: JCODE_SWARM_STALL_AFTER_SECS, JCODE_SWARM_STALL_NUDGE
swarm_stall_after_secs = 600
# swarm_stall_nudge = false
#
# Agent profiles: persona, tool allowlist, effort and model per kind of agent.
# Built-ins: orchestrator, task, sonic, scout, reviewer. Pick one per worker
# with the swarm tool's `profile` or a todo lane's `lane_profile`. A table
# named like a built-in overrides only the fields it sets. `tools` narrows
# [tools], it never widens it.
# root_profile = "orchestrator"   # applied to new root sessions
# [agents.profiles.scout]
# model = "claude-haiku-5-5"
# effort = "medium"
# tools = ["read", "agentgrep", "batch", "bash", "todo", "swarm"]
# skills = false
# instructions_file = "~/.jcode/profiles/scout.md"
#
# Model prompts: text per model family or exact model, matched by glob on the
# model ID (`provider:model` when the pattern has a colon). Every matching rule
# applies in order: `append` adds after the default instructions, `replace`
# swaps them out (the last matching replace wins). Lines starting with
# `<!-- tools: name -->` stay only when the session has that tool.
# [[agents.model_prompts]]
# match = ["claude-*"]
# mode = "append"
# instructions = "Prefer short answers. Batch independent reads."
# [[agents.model_prompts]]
# match = ["gpt-6*-sol"]
# mode = "replace"
# instructions_file = "~/.jcode/prompts/sol.md"
#
# Advisor: a stronger model the agent consults with the `advisor` tool. It
# sees a digest of the session (requests, the agent's messages, one line per
# tool call), never raw tool output, and answers NOTE, CONCERN or BLOCKER.
# Unset model means no advisor tool. With auto_review, every turn that ran
# tools is reviewed when it ends, and a CONCERN or BLOCKER wakes the agent.
# [agents.advisor]
# model = "claude-opus-5-5"
# effort = "high"
# max_digest_tokens = 12000
# auto_review = false
#
# Recall uses Jev typed Decisions directly, without embeddings or a sidecar LLM.
# Provider values: auto, jcode, openrouter, typesafe, laya, aimlapi.
# auto prefers Jcode, then OpenRouter, TypeSafe, AI/ML API credentials.
# laya uses a local/self-hosted laya-serve (/v1/systemone, default http://127.0.0.1:8080,
# override via JCODE_LAYA_BASE_URL or LAYA_BASE_URL, optional LAYA_API_KEY in laya.env).
# Env override: JCODE_MEMORY_JEV_PROVIDER
# memory_jev_provider = "auto"

# Opt in to automatic relevance-judged recall and Decisions validation of
# sidecar-extracted memories (default false). On Decisions failure, automatic
# recall injects nothing and extraction falls back to local exact deduplication.
# memory_auto_recall = false
# Optional per-purpose Jev Decisions model overrides. Unset preserves the
# selected provider's existing model. Environment overrides take precedence.
# Env overrides: JCODE_MEMORY_JEV_MODEL, JCODE_BROWSER_JEV_MODEL, JCODE_VOICE_JEV_MODEL
# memory_jev_model = "typesafe/jev-1.14"
# browser_jev_model = "typesafe/jev-1.14"
# voice_jev_model = "typesafe/jev-1.14"
# Minimum relevance probability (0.8..=1.0). Invalid values fail closed.
# memory_jev_threshold = 0.8
# BYOK: OPENROUTER_API_KEY, TYPESAFE_API_KEY, or AIMLAPI_API_KEY.
# Jcode requires an eligible subscription and gateway memory_jev capability.
# With a Jcode login and an older gateway, explicitly select a BYOK provider.
# No fallback after entitlement, auth, billing, or network failure; no silent BYOK spend.
# Memories remain local; the query and candidate memories go to the selected provider.
# No keys? Local memory list/search/remember/forget still work.
#
# Optional text-generating extraction is separate from recall. Disable it to
# learn only through the main agent's explicit memory writes.
# (OpenAI defaults to gpt-5.6-luna with reasoning effort "none").
# Env overrides: JCODE_MEMORY_SIDECAR_ENABLED, JCODE_MEMORY_MODEL
# memory_sidecar_enabled = true
# memory_model = "gpt-5.6-luna"
# Legacy memory_rerank_* and memory_embedding_* settings are accepted for
# backwards compatibility, but have no effect on Jev recall.

[terminal]
# Without a hook, clients inside tmux automatically use a right-side pane.
# Set JCODE_TERMINAL to force a supported terminal emulator instead.
# External command that takes over headed session spawns (swarm agents,
# resume-in-new-terminal, self-dev windows, restart restores).
#
# When set, jcode runs `<spawn_hook> <jcode-binary> <args...>` instead of
# opening a terminal emulator itself. The hook receives JCODE_SPAWN_* env vars
# describing the spawn so multiplexers/wrappers can decide where it appears:
#   JCODE_SPAWN_KIND        - "swarm-agent", "resume", "selfdev", "restart", ...
#   JCODE_SPAWN_SESSION_ID  - session the window will run
#   JCODE_SPAWN_TITLE       - suggested window/tab title
#   JCODE_SPAWN_CWD         - session working directory (also the hook's cwd)
#   JCODE_SPAWN_PROGRAM     - jcode binary path
#   JCODE_SPAWN_COMMAND     - full shell-escaped command line
#   JCODE_SPAWN_SWARM_ID / JCODE_SPAWN_COORDINATOR_SESSION_ID (swarm spawns)
# If the hook fails to start, jcode falls back to built-in terminal detection.
# Env override: JCODE_SPAWN_HOOK (set empty to disable a config hook).
#
# Examples:
#   spawn_hook = "tmux new-window"                # tmux window per agent
#   spawn_hook = "kitty @ launch --type=tab --"   # kitty tab per agent
#   spawn_hook = "~/bin/jcode-spawn-router"       # custom placement script
# spawn_hook = ""
#
# External command used to focus/raise an existing session window, replacing
# the built-in wmctrl/xdotool title search. Receives JCODE_FOCUS_SESSION_ID
# and JCODE_FOCUS_TITLE env vars. Pair with spawn_hook so the program that
# placed the window also brings it to the front.
# Env override: JCODE_FOCUS_HOOK (set empty to disable a config hook).
#
# Example:
#   focus_hook = "~/bin/jcode-focus-router"
# focus_hook = ""
#
# macOS only: terminal that the Cmd+; launch hotkey and in-app session spawns
# open jcode into. One of: ghostty, iterm2, wezterm, warp, alacritty, vscode,
# terminal (Apple Terminal). Preferred over the legacy
# ~/.jcode/preferred_terminal.json file. After changing this, re-run
# `jcode setup-hotkey` so the generated launcher script (Cmd+;) picks it up.
# preferred = "ghostty"

[notifications]
# Desktop notifications for interactive sessions (macOS Notification Center /
# Linux notify-send). Separate from [safety], which covers ambient-mode
# ntfy/email/channel notifications.
#
# Notify when an agent turn finishes. Fires only for long turns and, by
# default, only while the terminal window is unfocused. The notification is a
# compact summary: session name, duration, todo progress, and a snippet of the
# final assistant message.
# turn_complete = true
# Minimum turn duration (seconds) before notifying (default: 120)
# turn_complete_min_secs = 120
# Lower threshold (seconds) when the session has todos, since todos indicate
# task-style work worth reporting sooner (default: 30)
# turn_complete_todo_min_secs = 30
# Only notify while the terminal window is unfocused (default: true)
# turn_complete_only_when_unfocused = true
# macOS Notification Center sound played on completion (e.g. "Glass", "Ping",
# "Hero"). Empty string disables the sound. Ignored on non-macOS. (default: "Glass")
# turn_complete_sound = "Glass"

[hooks]
# Synchronous tool-input transformers. Each receives the tool input JSON on
# stdin and may print replacement JSON on stdout. Failures and empty output
# retain the original input. Transformers run before pre_tool policy gates.
# pre_tool_transform = ["~/.jcode/plugins/rtk-transform"]
# pre_tool_transform_timeout_ms = 500
# Lifecycle hooks: external commands jcode runs at well-defined points so other
# programs can observe or gate agent behavior. Commands are parsed shell-style
# (quotes work) but executed directly, with JCODE_HOOK_* env vars describing
# the event:
#   JCODE_HOOK_EVENT       - "turn_start", "turn_end", "session_start",
#                            "session_end", "pre_tool", "post_tool"
#   JCODE_HOOK_SESSION_ID  - the session the event belongs to
#   JCODE_HOOK_CWD         - session working directory (also the hook's cwd)
#   JCODE_HOOK_PAYLOAD     - JSON mirror of all fields
# Hook processes get JCODE_HOOKS_DISABLED=1 so nested jcode calls don't recurse.
#
# Observers run for up to 10 seconds. Excess commands are dropped and logged
# at four observer commands or eight total hooks running in one process.
# Overrides (empty disables): JCODE_HOOK_TURN_START, JCODE_HOOK_TURN_END,
# JCODE_HOOK_SESSION_START, JCODE_HOOK_SESSION_END, JCODE_HOOK_PRE_TOOL,
# JCODE_HOOK_POST_TOOL.
#
# Runs when an agent turn begins, before the model starts generating and before
# the first pre_tool. Lets integrations detect the agent is working during the
# think/stream window before any tool call. Extra fields: JCODE_HOOK_MODEL,
# JCODE_HOOK_SOURCE ("chat"/"resume"/"ambient").
# turn_start = "~/bin/jcode-turn-start"
#
# Runs when an agent turn completes. Extra fields: JCODE_HOOK_STATUS
# ("ok"/"error"), JCODE_HOOK_DURATION_MS, JCODE_HOOK_MODEL,
# JCODE_HOOK_LAST_ASSISTANT_TEXT (first 4000 chars), JCODE_HOOK_ERROR.
# turn_end = "~/bin/jcode-turn-notify"
#
# Runs when a session becomes active. Extra: JCODE_HOOK_SOURCE
# ("create"/"attach"/"resume").
# session_start = ""
#
# Runs when a session closes normally. Extra: JCODE_HOOK_SOURCE ("close").
# session_end = ""
#
# Gate hook before every tool call. Receives JCODE_HOOK_TOOL_NAME and the tool
# input JSON on stdin (truncated copy in JCODE_HOOK_TOOL_INPUT). Exit 0 allows
# the call; exit 2 blocks it and stderr is shown to the model as the error;
# any other outcome (other exits, timeout, missing binary) fails open.
# pre_tool = "~/bin/jcode-tool-policy"
#
# Max milliseconds to wait for pre_tool before failing open (default: 5000).
# pre_tool_timeout_ms = 5000
#
# Runs after each tool call. Extra fields: JCODE_HOOK_TOOL_NAME,
# JCODE_HOOK_TOOL_CALL_ID, JCODE_HOOK_TOOL_INPUT (tool input JSON, 16 KB cap),
# JCODE_HOOK_TOUCHED_PATHS (newline-separated absolute paths),
# JCODE_HOOK_STATUS, JCODE_HOOK_DURATION_MS, JCODE_HOOK_OUTPUT_BYTES,
# JCODE_HOOK_ERROR.
# post_tool = ""
#
# Synchronous hook after each successful tool call. Same fields as post_tool,
# full tool input JSON on stdin. Anything it prints to stdout is appended to
# the tool result the model sees, so linters can report findings inline.
# post_tool_feedback = "~/bin/jcode-vale"
# post_tool_feedback_timeout_ms = 10000

[ambient]
# Ambient mode: background agent that maintains your codebase
# Enable ambient mode (default: false)
enabled = false
# Provider override (default: auto-select based on available credentials)
# provider = "claude"
# Model override (default: provider's strongest)
# model = "claude-sonnet-4-20250514"
# Allow API key usage (default: false, only OAuth to avoid surprise costs)
allow_api_keys = false
# Daily token budget when using API keys (optional)
# api_daily_budget = 100000
# Minimum interval between cycles in minutes
min_interval_minutes = 5
# Maximum interval between cycles in minutes
max_interval_minutes = 120
# Pause ambient when user has active session
pause_on_active_session = true
# Enable proactive work (new features, refactoring) vs garden-only (lint, format, deps)
proactive_work = true
# Branch prefix for proactive work
work_branch_prefix = "ambient/"
# Show ambient cycle in a terminal window (default: true)
# visible = true

[gateway]
# Enable WebSocket gateway for iOS/web clients
enabled = false
# TCP port for gateway listener
port = 7643
# Bind address (0.0.0.0 for LAN/Tailscale reachability)
bind_addr = "0.0.0.0"

[iroh]
# Enable the public-key Harness listener (requires a build with the iroh feature).
enabled = false

[session]
# Hibernate idle caches without interrupting active work. Set to 0 to disable.
# Environment override: JCODE_HIBERNATION_IDLE_SECS
hibernation_idle_secs = 1800
# Unload detached sessions (finished workers: at most 60s). Zero disables.
unload_idle_secs = 1800
# What an idle terminal client releases when it hibernates:
#   "caches"     - render caches only. Instant, lossless wake. (default)
#   "transcript" - also drop the transcript and reload it from the server on
#                  wake. Loses local-only notices and the exact scroll spot.
#   "exit"       - exit and resume on the next keystroke (~1s wake).
# Environment override: JCODE_HIBERNATION_MODE
hibernation_mode = "caches"

[power]
# Prevent automatic system sleep while any jcode session is actively working.
# Linux also blocks lid-switch suspend. On Windows and macOS see block_lid_close.
# The display may sleep.
# The guard is held only for as long as work is in flight. (default: true)
# Set JCODE_DISABLE_POWER_INHIBIT=1 to force-disable regardless of this setting.
prevent_sleep_while_streaming = true
# Also keep working when the lid closes on macOS and Windows while a session is
# working. Windows temporarily sets the power plan's lid close action to "Do
# nothing". macOS runs `sudo -n pmset -a disablesleep 1` and needs a passwordless
# sudoers rule for /usr/bin/pmset (skipped otherwise). Original settings are
# saved to ~/.jcode/lid_override.json and restored afterwards, even after a crash.
block_lid_close = true

[companion]
# `jcode companion` is a per-login helper that handles desktop effects for the
# shared server. Toggles apply when the companion starts. Restart it
# (`systemctl --user restart jcode-companion`, or kill it and relaunch Jcode)
# after changing them.
# Start it in the background when a Jcode client launches and none is running.
autostart = true
# Copilot-key push-to-talk (Linux). Also needs [dictation] global_devices.
voice = true
# Live waveform and transcript in the focused Jcode CLI while recording.
voice_waveform = true
# Desktop notifications for voice state. When off, recording still needs the
# waveform to be shown in a Jcode CLI as its visible indicator.
voice_notifications = true
# Hold the laptop Fn key to talk to the running always-on Jarvis session
# (`jcode --jarvis-always-on`) from any window, without changing focus. Needs
# Fn to reach Linux as KEY_FN on a [dictation] global_devices keyboard (on some
# laptops via a udev hwdb remap). Fn shortcuts never record.
jarvis_fn_key = false
# Key for that: "fn" or "rightshift" (when Fn never reaches Linux). A bare
# tap sends what Jarvis just heard; Right Shift with another key types normally.
jarvis_key = "fn"
# With jarvis_fn_key: when no always-on Jarvis is running, an Fn hold opens one
# in a new terminal and sends what you said once it is ready.
jarvis_fn_launch = true
# Extra flags for that Jarvis, after --jarvis-always-on, e.g. ["--jarvis-screen"].
jarvis_fn_launch_args = []
# Open URLs and files for the server. Off: clients use their own opener.
open = true
# Open new terminal windows for the server. Off: clients launch locally.
spawn_terminal = true
# Lid-close override while agents work (macOS/Windows, see [power]).
lid = true
# Automatically update the browser bridge (opt-in). Off: only `jcode browser setup` updates it.
browser_updates = false

[menubar]
# macOS only: show the jcode session count in the menu bar. Set to false to
# stop the menu bar helper (a running helper exits within a second).
# JCODE_NO_MENUBAR=1 also disables it.
enabled = true

[skill_suggestions]
# A cheap background judge proposes a skill after every few completed turns
# in sessions you drive, and infers pinned-mode states. It never delays a turn.
enabled = true
# Judge after every N completed turns (an active todo phase change adds a run).
every_turns = 3
# Minimum judge confidence (0.0-1.0) for a suggestion to be shown.
min_confidence = 0.6
# Sidecar model override; defaults to the memory sidecar model.
# model = ""

[safety]
# Notification settings for ambient mode events

# ntfy.sh push notifications (free, phone app: https://ntfy.sh)
# ntfy_topic = "jcode-ambient-your-secret-topic"
# ntfy_server = "https://ntfy.sh"

# Desktop notifications via notify-send (default: true)
desktop_notifications = true

# Email notifications via SMTP
# email_enabled = false
# email_to = "you@example.com"
# email_from = "jcode@example.com"
# email_smtp_host = "smtp.gmail.com"
# email_smtp_port = 587
# Password via env: JCODE_SMTP_PASSWORD (preferred) or config below
# email_password = ""

# IMAP for email replies (reply to ambient emails to send directives)
# email_reply_enabled = false
# email_imap_host = "imap.gmail.com"
# email_imap_port = 993

# Telegram notifications via Bot API (free, https://telegram.org)
# telegram_enabled = false
# telegram_bot_token = ""  # From @BotFather (prefer JCODE_TELEGRAM_BOT_TOKEN env var)
# telegram_chat_id = ""    # Your user/chat ID
# telegram_reply_enabled = false  # Reply to bot messages to send directives

# Discord notifications via Bot API (https://discord.com/developers)
# discord_enabled = false
# discord_bot_token = ""     # From Discord Developer Portal (prefer JCODE_DISCORD_BOT_TOKEN env var)
# discord_channel_id = ""    # Channel ID to post in
# discord_bot_user_id = ""   # Bot's user ID (for filtering own messages)
# discord_reply_enabled = false  # Messages in channel become agent directives

# Jade cloud relay (outbound-only long polling, disabled by default).
# Prefer environment variables for secrets:
# JCODE_JADE_RELAY_API_BASE, JCODE_JADE_RELAY_TOKEN, JCODE_JADE_RELAY_TOKEN_ID,
# JCODE_JADE_RELAY_USER_ID, JCODE_JADE_RELAY_SESSION_ID.
# jade_relay_enabled = false
# jade_relay_reply_enabled = false   # Deliver cloud prompts to one configured live session.
# jade_relay_launch_enabled = false  # Allow cloud device commands to open headed local sessions.
# jade_relay_launch_working_dir = "" # Optional default cwd for launched sessions.
	"##;

        // Substitute platform-specific defaults from the keybinding registry.
        let p = jcode_config_types::KeybindingPlatform::current();
        let effort_increase =
            jcode_config_types::default_binding("effort_increase", p).unwrap_or("alt+right");
        let effort_decrease =
            jcode_config_types::default_binding("effort_decrease", p).unwrap_or("alt+left");
        default_content
            .replace("@EFFORT_INCREASE@", effort_increase)
            .replace("@EFFORT_DECREASE@", effort_decrease)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shipped template is a hand-maintained string, so a typo in it ships
    /// a config file that jcode itself cannot read. Parse it here.
    #[test]
    fn default_config_template_parses() {
        let template = Config::default_config_file_contents();
        let config =
            toml::from_str::<Config>(&template).expect("the shipped config template must parse");
        assert!(config.tools.codemode);
        assert!(!config.tools.user_response);
        assert_eq!(config.compaction.reactive_threshold, 0.80);
        assert_eq!(config.compaction.reactive_threshold_tokens, Some(400_000));
        assert_eq!(config.compaction.proactive_floor, 0.40);
        assert_eq!(config.compaction.proactive_floor_tokens, 150_000);
        assert_eq!(
            config.provider.anthropic_reasoning_effort.as_deref(),
            Some("low")
        );
        assert_eq!(config.tools.mcp_tools, McpToolsMode::Auto);
        assert_eq!(config.tools.mcp_tools_token_threshold, 8_000);
        assert_eq!(config.tools.auto_background_timeout_ms, 3_000);
        assert_eq!(config.session.hibernation_idle_secs, 1800);
        assert!(
            config.display.show_thinking,
            "the shipped user config must request model reasoning"
        );
        assert!(
            config.display.debug_socket,
            "the shipped user config must enable the owner-only debug socket"
        );
        assert_eq!(
            config.display.reasoning_display(),
            ReasoningDisplayMode::Full,
            "the shipped user config must keep the full reasoning trace visible"
        );
    }

    #[test]
    fn codemode_defaults_on_and_can_be_disabled() {
        assert!(ToolConfig::default().codemode);
        assert!(FeatureConfig::default().code_mode);
        let off: Config = toml::from_str("[features]\ncode_mode = false\n").unwrap();
        assert!(!off.features.code_mode);
        assert!(off.tools.codemode);
        for contents in ["", "[tools]\n", "[tools]\ncodemode = true\n"] {
            let config: Config = toml::from_str(contents).unwrap();
            assert!(config.tools.codemode);
        }
        let disabled: Config = toml::from_str("[tools]\ncodemode = false\n").unwrap();
        assert!(!disabled.tools.codemode);
        let encoded = toml::to_string(&disabled).unwrap();
        let restored: Config = toml::from_str(&encoded).unwrap();
        assert!(!restored.tools.codemode);
    }

    #[test]
    fn user_response_defaults_off_and_can_be_enabled() {
        assert!(!ToolConfig::default().user_response);
        for contents in ["", "[tools]\n", "[tools]\nuser_response = false\n"] {
            let config: Config = toml::from_str(contents).unwrap();
            assert!(!config.tools.user_response);
        }
        let enabled: Config = toml::from_str("[tools]\nuser_response = true\n").unwrap();
        assert!(enabled.tools.user_response);
        let restored: Config = toml::from_str(&toml::to_string(&enabled).unwrap()).unwrap();
        assert!(restored.tools.user_response);
    }

    #[test]
    fn session_hibernation_config_defaults_and_roundtrips() {
        let legacy: Config = toml::from_str("").unwrap();
        assert_eq!(legacy.session.hibernation_idle_secs, 1800);
        let disabled: Config = toml::from_str("[session]\nhibernation_idle_secs = 0\n").unwrap();
        assert_eq!(disabled.session.hibernation_idle_secs, 0);
        let encoded = toml::to_string(&disabled).unwrap();
        let restored: Config = toml::from_str(&encoded).unwrap();
        assert_eq!(restored.session.hibernation_idle_secs, 0);
        let exit: Config = toml::from_str("[session]\nhibernation_mode = \"exit\"\n").unwrap();
        assert_eq!(
            exit.session.hibernation_mode,
            jcode_config_types::HibernationMode::Exit
        );
    }

    /// Colors are only discoverable if the template mentions them, since most
    /// users read the generated config rather than the docs.
    #[test]
    fn default_config_template_documents_colors() {
        let template = Config::default_config_file_contents();
        assert!(
            template.contains("[display.colors]"),
            "the template should show how to configure colors"
        );
        assert!(
            template.contains("/colors"),
            "the template should point at the /colors command"
        );
    }

    /// Uncommenting the documented color example must actually work, which is
    /// the thing a user will literally do.
    #[test]
    fn documented_color_example_is_valid_when_uncommented() {
        let template = Config::default_config_file_contents();
        let start = template
            .find("# [display.colors]")
            .expect("template documents a colors section");
        let example: String = template[start..]
            .lines()
            .take_while(|line| line.starts_with("# ") || line == &"#")
            .map(|line| {
                format!(
                    "{}\n",
                    line.trim_start_matches("# ").trim_start_matches('#')
                )
            })
            .collect();

        let parsed: Config = toml::from_str(&example).expect("uncommented example must parse");
        assert!(
            !parsed.display.colors.is_empty(),
            "the example should set some colors, got {:?}",
            parsed.display.colors
        );
        for (role, value) in &parsed.display.colors {
            assert!(
                jcode_config_types::DisplayConfig::default()
                    .colors
                    .is_empty(),
                "colors should default to empty"
            );
            assert_eq!(value.len(), 7, "{role} example should be #rrggbb: {value}");
        }
    }
}
