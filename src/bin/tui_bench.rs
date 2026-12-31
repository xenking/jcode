use anyhow::Result;
use clap::{Parser, ValueEnum};
use jcode::perf::{SyntheticSystemProfile, TuiPerfPolicy, tui_policy_for};
use jcode::tui::TuiState;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde::Serialize;
use serde_json::json;
use std::time::Instant;

#[path = "tui_bench/state.rs"]
mod state;
#[path = "tui_bench/side_panel.rs"]
mod tui_bench_side_panel;

use state::BenchState;

fn percentile_ms(samples_ms: &[f64], percentile: f64) -> f64 {
    if samples_ms.is_empty() {
        return 0.0;
    }
    let percentile = percentile.clamp(0.0, 1.0);
    let rank = ((samples_ms.len() - 1) as f64 * percentile).round() as usize;
    samples_ms[rank.min(samples_ms.len() - 1)]
}

#[derive(Debug, Clone, Default, Serialize)]
struct TimingSummary {
    avg_ms: f64,
    p50_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
    max_ms: f64,
}

#[derive(Debug, Clone, Default, Serialize)]
struct SidePanelFrameProfile {
    frame: usize,
    ms: f64,
    markdown_renders: u64,
    mermaid_requests: u64,
    mermaid_cache_hits: u64,
    mermaid_cache_misses: u64,
    mermaid_render_success: u64,
    side_panel_markdown_hits: u64,
    side_panel_markdown_misses: u64,
    side_panel_render_hits: u64,
    side_panel_render_misses: u64,
    deferred_pending_after: usize,
    deferred_enqueued: u64,
    deferred_deduped: u64,
    deferred_worker_renders: u64,
    image_state_hits: u64,
    image_state_misses: u64,
    fit_state_reuse_hits: u64,
    fit_protocol_rebuilds: u64,
    viewport_state_reuse_hits: u64,
    viewport_protocol_rebuilds: u64,
}

#[derive(Debug, Clone, Default, Serialize)]
struct MermaidUiBenchmarkSummary {
    protocol_supported: bool,
    protocol: Option<String>,
    pending_frames: usize,
    protocol_render_frames: usize,
    protocol_rebuild_frames: usize,
    first_worker_render_frame: Option<usize>,
    first_protocol_render_frame: Option<usize>,
    first_deferred_idle_frame: Option<usize>,
    time_to_first_worker_render_ms: Option<f64>,
    time_to_first_protocol_render_ms: Option<f64>,
    time_to_deferred_idle_ms: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
struct TuiPolicySummary {
    source: String,
    tier: String,
    redraw_fps: u32,
    animation_fps: u32,
    enable_decorative_animations: bool,
    enable_focus_change: bool,
    enable_mouse_capture: bool,
    enable_keyboard_enhancement: bool,
    simplified_model_picker: bool,
    linked_side_panel_refresh_ms: u64,
}

fn summarize_policy(source: &str, policy: TuiPerfPolicy) -> TuiPolicySummary {
    TuiPolicySummary {
        source: source.to_string(),
        tier: policy.tier.label().to_string(),
        redraw_fps: policy.redraw_fps,
        animation_fps: policy.animation_fps,
        enable_decorative_animations: policy.enable_decorative_animations,
        enable_focus_change: policy.enable_focus_change,
        enable_mouse_capture: policy.enable_mouse_capture,
        enable_keyboard_enhancement: policy.enable_keyboard_enhancement,
        simplified_model_picker: policy.simplified_model_picker,
        linked_side_panel_refresh_ms: policy.linked_side_panel_refresh_interval.as_millis() as u64,
    }
}

fn summarize_timing(samples_ms: &[f64]) -> TimingSummary {
    if samples_ms.is_empty() {
        return TimingSummary::default();
    }
    let mut sorted = samples_ms.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    TimingSummary {
        avg_ms: samples_ms.iter().sum::<f64>() / samples_ms.len() as f64,
        p50_ms: percentile_ms(&sorted, 0.50),
        p95_ms: percentile_ms(&sorted, 0.95),
        p99_ms: percentile_ms(&sorted, 0.99),
        max_ms: sorted.last().copied().unwrap_or(0.0),
    }
}

fn summarize_mermaid_ui(
    profiles: &[SidePanelFrameProfile],
    protocol_supported: bool,
    protocol: Option<String>,
) -> MermaidUiBenchmarkSummary {
    let mut elapsed_ms = 0.0;
    let mut first_worker_render_frame = None;
    let mut first_protocol_render_frame = None;
    let mut first_deferred_idle_frame = None;
    let mut saw_pending = false;
    let mut pending_frames = 0usize;
    let mut protocol_render_frames = 0usize;
    let mut protocol_rebuild_frames = 0usize;
    let mut time_to_first_worker_render_ms = None;
    let mut time_to_first_protocol_render_ms = None;
    let mut time_to_deferred_idle_ms = None;

    for profile in profiles {
        elapsed_ms += profile.ms;
        if profile.deferred_pending_after > 0 {
            saw_pending = true;
            pending_frames += 1;
        }
        if first_worker_render_frame.is_none() && profile.deferred_worker_renders > 0 {
            first_worker_render_frame = Some(profile.frame);
            time_to_first_worker_render_ms = Some(elapsed_ms);
        }
        let protocol_rendered = profile.image_state_hits > 0
            || profile.image_state_misses > 0
            || profile.fit_state_reuse_hits > 0
            || profile.fit_protocol_rebuilds > 0
            || profile.viewport_state_reuse_hits > 0
            || profile.viewport_protocol_rebuilds > 0;
        if protocol_rendered {
            protocol_render_frames += 1;
            if first_protocol_render_frame.is_none() {
                first_protocol_render_frame = Some(profile.frame);
                time_to_first_protocol_render_ms = Some(elapsed_ms);
            }
        }
        if profile.fit_protocol_rebuilds > 0 || profile.viewport_protocol_rebuilds > 0 {
            protocol_rebuild_frames += 1;
        }
        if saw_pending && first_deferred_idle_frame.is_none() && profile.deferred_pending_after == 0
        {
            first_deferred_idle_frame = Some(profile.frame);
            time_to_deferred_idle_ms = Some(elapsed_ms);
        }
    }

    MermaidUiBenchmarkSummary {
        protocol_supported,
        protocol,
        pending_frames,
        protocol_render_frames,
        protocol_rebuild_frames,
        first_worker_render_frame,
        first_protocol_render_frame,
        first_deferred_idle_frame,
        time_to_first_worker_render_ms,
        time_to_first_protocol_render_ms,
        time_to_deferred_idle_ms,
    }
}

#[derive(Parser, Debug)]
#[command(name = "tui_bench")]
#[command(about = "Autonomous TUI render benchmark")]
struct Args {
    /// Number of frames to render
    #[arg(long, default_value = "300")]
    frames: usize,

    /// Terminal width
    #[arg(long, default_value = "120")]
    width: u16,

    /// Terminal height
    #[arg(long, default_value = "40")]
    height: u16,

    /// Number of user/assistant turns to generate
    #[arg(long, default_value = "200")]
    turns: usize,

    /// User message length (chars)
    #[arg(long, default_value = "120")]
    user_len: usize,

    /// Assistant message length (chars)
    #[arg(long, default_value = "600")]
    assistant_len: usize,

    /// Streaming chunk size (chars)
    #[arg(long, default_value = "80")]
    stream_chunk: usize,

    /// Scroll cycle length (frames)
    #[arg(long, default_value = "80")]
    scroll_cycle: usize,

    /// Benchmark mode
    #[arg(long, value_enum, default_value = "idle")]
    mode: BenchMode,

    /// Side panel content source (used with --mode side-panel)
    #[arg(long, value_enum, default_value = "managed")]
    side_panel_source: SidePanelSource,

    /// Number of mermaid blocks to generate in side panel content
    #[arg(long, default_value = "4")]
    side_panel_mermaids: usize,

    /// Load realistic benchmark content from a saved session id or path
    #[arg(long)]
    session: Option<String>,

    /// Focus a specific side-panel page when loading from a session
    #[arg(long)]
    side_panel_page: Option<String>,

    /// Max historical session messages to import into the benchmark chat column
    #[arg(long, default_value = "120")]
    session_max_messages: usize,

    /// For synthetic linked-file side-panel benches, rewrite the file every N frames
    #[arg(long, default_value = "0")]
    linked_refresh_every: usize,

    /// Exclude the first N frames when reporting steady-state metrics
    #[arg(long, default_value = "1")]
    warmup_frames: usize,

    /// Emit machine-readable JSON benchmark output
    #[arg(long, default_value_t = false)]
    json: bool,

    /// Skip proactive side-panel prewarming before the benchmark loop
    #[arg(long, default_value_t = false)]
    no_side_panel_prewarm: bool,

    /// Report policy as if running under a synthetic environment profile
    #[arg(long, value_enum)]
    synthetic_profile: Option<BenchSyntheticProfile>,

    /// Keep any existing mermaid cache instead of forcing a cold-cache benchmark start
    #[arg(long, default_value_t = false)]
    keep_mermaid_cache: bool,

    /// Number of inline images in the simulated transcript (--mode image-scroll)
    #[arg(long, default_value = "60")]
    images: usize,

    /// Number of inline images visible per frame (--mode image-scroll)
    #[arg(long, default_value = "3")]
    images_visible: usize,
}

#[derive(Copy, Clone, Debug, ValueEnum)]
enum BenchMode {
    Idle,
    Streaming,
    FileDiff,
    SidePanel,
    CopySelection,
    MermaidUi,
    MermaidFlicker,
    ImageScroll,
}

#[derive(Copy, Clone, Debug, ValueEnum)]
enum SidePanelSource {
    Managed,
    LinkedFile,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum BenchSyntheticProfile {
    Native,
    Wsl,
    WslWindowsTerminal,
}

impl BenchSyntheticProfile {
    fn to_system_profile(self) -> SyntheticSystemProfile {
        match self {
            Self::Native => SyntheticSystemProfile::Native,
            Self::Wsl => SyntheticSystemProfile::Wsl,
            Self::WslWindowsTerminal => SyntheticSystemProfile::WslWindowsTerminal,
        }
    }
}

fn make_text(len: usize) -> String {
    let base = "lorem ipsum dolor sit amet consectetur adipiscing elit";
    let mut out = String::with_capacity(len + base.len());
    while out.len() < len {
        out.push_str(base);
        out.push(' ');
    }
    out.truncate(len);
    out
}

fn main() -> Result<()> {
    if jcode_env::var("JCODE_TUI_PROFILE").is_ok() {
        jcode::logging::init();
        if let Some(path) = jcode::logging::log_path() {
            println!("profile_log: {}", path.display());
        }
    }
    let args = Args::parse();
    let mut state = BenchState::from_args(&args)?;
    let stream_text = make_text(args.assistant_len.max(args.stream_chunk));

    if matches!(args.mode, BenchMode::MermaidFlicker) {
        let result = jcode::tui::mermaid::debug_flicker_benchmark(args.frames.max(4));
        println!("mode: {:?}", args.mode);
        println!("steps: {}", result.steps);
        println!("protocol_supported: {}", result.protocol_supported);
        if let Some(protocol) = &result.protocol {
            println!("protocol: {}", protocol);
        }
        println!("fit_avg_ms: {:.2}", result.fit_timing.avg_ms);
        println!("fit_p95_ms: {:.2}", result.fit_timing.p95_ms);
        println!("viewport_avg_ms: {:.2}", result.viewport_timing.avg_ms);
        println!("viewport_p95_ms: {:.2}", result.viewport_timing.p95_ms);
        println!(
            "viewport_protocol_rebuilds: {}",
            result.deltas.viewport_protocol_rebuilds
        );
        println!(
            "viewport_state_reuse_hits: {}",
            result.deltas.viewport_state_reuse_hits
        );
        println!(
            "fit_protocol_rebuilds: {}",
            result.deltas.fit_protocol_rebuilds
        );
        println!(
            "fit_state_reuse_hits: {}",
            result.deltas.fit_state_reuse_hits
        );
        println!("clear_operations: {}", result.deltas.clear_operations);
        println!(
            "viewport_protocol_rebuild_rate: {:.4}",
            result.viewport_protocol_rebuild_rate
        );
        println!(
            "fit_protocol_rebuild_rate: {:.4}",
            result.fit_protocol_rebuild_rate
        );
        return Ok(());
    }

    if matches!(args.mode, BenchMode::ImageScroll) {
        let result = jcode::tui::mermaid::debug_image_scroll_benchmark(
            args.images,
            args.frames.max(4),
            args.images_visible,
        );
        if args.json {
            println!("{}", serde_json::to_string_pretty(&result)?);
            return Ok(());
        }
        println!("mode: {:?}", args.mode);
        println!("protocol: {}", result.protocol.as_deref().unwrap_or("none"));
        println!("images: {}", result.images);
        println!("frames: {}", result.frames);
        println!("visible_per_frame: {}", result.visible_per_frame);
        println!("frame_avg_ms: {:.4}", result.frame_timing.avg_ms);
        println!("frame_p95_ms: {:.4}", result.frame_timing.p95_ms);
        println!("frame_p99_ms: {:.4}", result.frame_timing.p99_ms);
        println!("frame_max_ms: {:.4}", result.frame_timing.max_ms);
        println!("cache_stat_syscalls: {}", result.cache_stat_syscalls);
        println!(
            "cache_stat_syscalls_per_frame: {:.4}",
            result.cache_stat_syscalls_per_frame
        );
        println!("visible_draw_skips: {}", result.visible_draw_skips);
        println!("fit_protocol_rebuilds: {}", result.fit_protocol_rebuilds);
        println!("fit_state_reuse_hits: {}", result.fit_state_reuse_hits);
        println!(
            "retained_image_state_source_bytes: {}",
            result.retained_image_state_source_bytes
        );
        println!(
            "retained_source_cache_decoded_bytes: {}",
            result.retained_source_cache_decoded_bytes
        );
        println!(
            "retained_fitted_source_decoded_bytes: {}",
            result.retained_fitted_source_decoded_bytes
        );
        println!(
            "retained_working_set_estimate_bytes: {}",
            result.retained_working_set_estimate_bytes
        );
        return Ok(());
    }

    let profile_mermaid_ui = matches!(args.mode, BenchMode::MermaidUi);
    let profile_side_panel = matches!(args.mode, BenchMode::SidePanel | BenchMode::MermaidUi);
    if profile_side_panel {
        jcode::tui::mermaid::init_picker();
        jcode::tui::mermaid::clear_active_diagrams();
        jcode::tui::mermaid::clear_streaming_preview_diagram();
        jcode::tui::clear_side_panel_render_caches();
        jcode::tui::reset_side_panel_debug_stats();
        jcode::tui::markdown::reset_debug_stats();
        jcode::tui::mermaid::reset_debug_stats();
        if !args.keep_mermaid_cache
            && let Err(error) = jcode::tui::mermaid::clear_cache()
        {
            jcode::logging::warn(&format!("Could not clear Mermaid benchmark cache: {error}"));
        }
        if !args.no_side_panel_prewarm {
            state.prewarm_side_panel(args.width, args.height);
        }
    }

    let backend = TestBackend::new(args.width, args.height);
    let mut terminal = Terminal::new(backend)?;

    let start = Instant::now();
    let mut frame_times_ms: Vec<f64> = Vec::with_capacity(args.frames);
    let mut copy_extract_times_ms: Vec<f64> = Vec::new();
    let mut copy_extract_bytes: usize = 0;
    let mut side_panel_profiles: Vec<SidePanelFrameProfile> = Vec::new();
    for frame in 0..args.frames {
        state.prepare_frame(&args, frame, &stream_text)?;
        let markdown_before = profile_side_panel.then(jcode::tui::markdown::debug_stats);
        let mermaid_before = profile_side_panel.then(jcode::tui::mermaid::debug_stats);
        let side_panel_before = profile_side_panel.then(jcode::tui::side_panel_debug_stats);
        let frame_start = Instant::now();
        terminal.draw(|f| jcode::tui::render_frame(f, &state))?;
        let frame_ms = frame_start.elapsed().as_secs_f64() * 1000.0;
        frame_times_ms.push(frame_ms);
        if matches!(args.mode, BenchMode::CopySelection)
            && frame >= args.warmup_frames
            && frame % 8 == 0
            && let Some(range) = state.copy_selection_range()
        {
            let copy_start = Instant::now();
            if let Some(text) = jcode::tui::debug_copy_selection_text_for_bench(range) {
                copy_extract_bytes = copy_extract_bytes.saturating_add(text.len());
            }
            copy_extract_times_ms.push(copy_start.elapsed().as_secs_f64() * 1000.0);
        }
        if let (Some(markdown_before), Some(mermaid_before), Some(side_panel_before)) =
            (markdown_before, mermaid_before, side_panel_before)
        {
            let markdown_after = jcode::tui::markdown::debug_stats();
            let mermaid_after = jcode::tui::mermaid::debug_stats();
            let side_panel_after = jcode::tui::side_panel_debug_stats();
            side_panel_profiles.push(SidePanelFrameProfile {
                frame,
                ms: frame_ms,
                markdown_renders: markdown_after
                    .total_renders
                    .saturating_sub(markdown_before.total_renders),
                mermaid_requests: mermaid_after
                    .total_requests
                    .saturating_sub(mermaid_before.total_requests),
                mermaid_cache_hits: mermaid_after
                    .cache_hits
                    .saturating_sub(mermaid_before.cache_hits),
                mermaid_cache_misses: mermaid_after
                    .cache_misses
                    .saturating_sub(mermaid_before.cache_misses),
                mermaid_render_success: mermaid_after
                    .render_success
                    .saturating_sub(mermaid_before.render_success),
                side_panel_markdown_hits: side_panel_after
                    .markdown_cache_hits
                    .saturating_sub(side_panel_before.markdown_cache_hits),
                side_panel_markdown_misses: side_panel_after
                    .markdown_cache_misses
                    .saturating_sub(side_panel_before.markdown_cache_misses),
                side_panel_render_hits: side_panel_after
                    .render_cache_hits
                    .saturating_sub(side_panel_before.render_cache_hits),
                side_panel_render_misses: side_panel_after
                    .render_cache_misses
                    .saturating_sub(side_panel_before.render_cache_misses),
                deferred_pending_after: mermaid_after.deferred_pending,
                deferred_enqueued: mermaid_after
                    .deferred_enqueued
                    .saturating_sub(mermaid_before.deferred_enqueued),
                deferred_deduped: mermaid_after
                    .deferred_deduped
                    .saturating_sub(mermaid_before.deferred_deduped),
                deferred_worker_renders: mermaid_after
                    .deferred_worker_renders
                    .saturating_sub(mermaid_before.deferred_worker_renders),
                image_state_hits: mermaid_after
                    .image_state_hits
                    .saturating_sub(mermaid_before.image_state_hits),
                image_state_misses: mermaid_after
                    .image_state_misses
                    .saturating_sub(mermaid_before.image_state_misses),
                fit_state_reuse_hits: mermaid_after
                    .fit_state_reuse_hits
                    .saturating_sub(mermaid_before.fit_state_reuse_hits),
                fit_protocol_rebuilds: mermaid_after
                    .fit_protocol_rebuilds
                    .saturating_sub(mermaid_before.fit_protocol_rebuilds),
                viewport_state_reuse_hits: mermaid_after
                    .viewport_state_reuse_hits
                    .saturating_sub(mermaid_before.viewport_state_reuse_hits),
                viewport_protocol_rebuilds: mermaid_after
                    .viewport_protocol_rebuilds
                    .saturating_sub(mermaid_before.viewport_protocol_rebuilds),
            });
        }
    }
    let elapsed = start.elapsed();

    let total_ms = elapsed.as_secs_f64() * 1000.0;
    let avg_ms = total_ms / args.frames.max(1) as f64;
    let fps = if elapsed.as_secs_f64() > 0.0 {
        args.frames as f64 / elapsed.as_secs_f64()
    } else {
        0.0
    };
    let total_summary = summarize_timing(&frame_times_ms);
    let warm_start = args.warmup_frames.min(frame_times_ms.len());
    let warm_summary = summarize_timing(&frame_times_ms[warm_start..]);
    let first_frame_ms = frame_times_ms.first().copied().unwrap_or(0.0);
    let side_panel_final_stats = profile_side_panel.then(jcode::tui::side_panel_debug_stats);
    let markdown_final_stats = profile_side_panel.then(jcode::tui::markdown::debug_stats);
    let mermaid_final_stats = profile_side_panel.then(jcode::tui::mermaid::debug_stats);
    let mermaid_ui_summary = if profile_mermaid_ui {
        Some(summarize_mermaid_ui(
            &side_panel_profiles,
            jcode::tui::mermaid::protocol_type().is_some(),
            jcode::tui::mermaid::protocol_type().map(|p| format!("{:?}", p)),
        ))
    } else {
        None
    };
    let actual_policy = summarize_policy("detected", jcode::perf::tui_policy());
    let synthetic_policy = args.synthetic_profile.map(|kind| {
        let synthetic = jcode::perf::synthetic_profile(kind.to_system_profile());
        summarize_policy(
            kind.to_system_profile().label(),
            tui_policy_for(&synthetic, &jcode::config::config().display),
        )
    });
    let cold_frame_count = side_panel_profiles
        .iter()
        .filter(|frame| {
            frame.markdown_renders > 0
                || frame.mermaid_cache_misses > 0
                || frame.mermaid_render_success > 0
                || frame.side_panel_markdown_misses > 0
                || frame.side_panel_render_misses > 0
        })
        .count();

    if args.json {
        let report = json!({
            "mode": format!("{:?}", args.mode),
            "width": args.width,
            "height": args.height,
            "frames": args.frames,
            "warmup_frames": args.warmup_frames,
            "prewarm_side_panel": profile_side_panel && !args.no_side_panel_prewarm,
            "keep_mermaid_cache": args.keep_mermaid_cache,
            "session": state.session_source(),
            "session_messages": if !state.display_messages().is_empty() { Some(state.display_messages().len()) } else { None },
            "tui_policy": {
                "detected": actual_policy,
                "synthetic": synthetic_policy,
            },
            "side_panel": if profile_side_panel {
                Some(json!({
                    "pages": state.side_panel().pages.len(),
                    "focused_page": state.side_panel().focused_page_id,
                    "final_cache_stats": side_panel_final_stats,
                    "markdown_stats": markdown_final_stats,
                    "mermaid_stats": mermaid_final_stats,
                    "mermaid_ui_summary": mermaid_ui_summary,
                    "cold_frame_count": cold_frame_count,
                    "frame_profiles": side_panel_profiles,
                }))
            } else {
                None
            },
            "timing": {
                "first_frame_ms": first_frame_ms,
                "total": total_summary,
                "warm": warm_summary,
                "fps": fps,
                "avg_total_ms": avg_ms,
            },
            "copy_selection": if matches!(args.mode, BenchMode::CopySelection) {
                Some(json!({
                    "extract_every_n_frames": 8,
                    "extract_samples": copy_extract_times_ms.len(),
                    "extract_bytes": copy_extract_bytes,
                    "extract_timing": summarize_timing(&copy_extract_times_ms),
                }))
            } else { None }
        });
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    println!("mode: {:?}", args.mode);
    println!("tui_policy_source: {}", actual_policy.source);
    println!("tui_policy_tier: {}", actual_policy.tier);
    println!("tui_policy_redraw_fps: {}", actual_policy.redraw_fps);
    println!("tui_policy_animation_fps: {}", actual_policy.animation_fps);
    println!(
        "tui_policy_decorative_animations: {}",
        actual_policy.enable_decorative_animations
    );
    println!(
        "tui_policy_focus_change: {}",
        actual_policy.enable_focus_change
    );
    println!(
        "tui_policy_keyboard_enhancement: {}",
        actual_policy.enable_keyboard_enhancement
    );
    println!(
        "tui_policy_simplified_model_picker: {}",
        actual_policy.simplified_model_picker
    );
    println!(
        "tui_policy_linked_refresh_ms: {}",
        actual_policy.linked_side_panel_refresh_ms
    );
    if let Some(synthetic_policy) = &synthetic_policy {
        println!("synthetic_tui_policy_source: {}", synthetic_policy.source);
        println!("synthetic_tui_policy_tier: {}", synthetic_policy.tier);
        println!(
            "synthetic_tui_policy_redraw_fps: {}",
            synthetic_policy.redraw_fps
        );
        println!(
            "synthetic_tui_policy_animation_fps: {}",
            synthetic_policy.animation_fps
        );
        println!(
            "synthetic_tui_policy_decorative_animations: {}",
            synthetic_policy.enable_decorative_animations
        );
        println!(
            "synthetic_tui_policy_focus_change: {}",
            synthetic_policy.enable_focus_change
        );
        println!(
            "synthetic_tui_policy_keyboard_enhancement: {}",
            synthetic_policy.enable_keyboard_enhancement
        );
        println!(
            "synthetic_tui_policy_simplified_model_picker: {}",
            synthetic_policy.simplified_model_picker
        );
        println!(
            "synthetic_tui_policy_linked_refresh_ms: {}",
            synthetic_policy.linked_side_panel_refresh_ms
        );
    }
    if let Some(session_source) = state.session_source() {
        println!("session: {}", session_source);
        println!("session_messages: {}", state.display_messages().len());
    }
    if matches!(args.mode, BenchMode::SidePanel | BenchMode::MermaidUi) {
        println!("side_panel_source: {:?}", args.side_panel_source);
        println!("side_panel_mermaids: {}", args.side_panel_mermaids);
        println!("side_panel_pages: {}", state.side_panel().pages.len());
        println!(
            "focused_side_panel_page: {}",
            state
                .side_panel()
                .focused_page_id
                .as_deref()
                .unwrap_or("none")
        );
        println!("side_panel_prewarm: {}", !args.no_side_panel_prewarm);
        println!("mermaid_cache_cold_start: {}", !args.keep_mermaid_cache);
        if let Some(summary) = &mermaid_ui_summary {
            println!("protocol_supported: {}", summary.protocol_supported);
            if let Some(protocol) = &summary.protocol {
                println!("protocol: {}", protocol);
            }
        }
    }
    println!("frames: {}", args.frames);
    println!("warmup_frames: {}", args.warmup_frames);
    println!("total_ms: {:.2}", total_ms);
    println!("avg_ms: {:.2}", avg_ms);
    println!("first_frame_ms: {:.2}", first_frame_ms);
    println!("p50_ms: {:.2}", total_summary.p50_ms);
    println!("p95_ms: {:.2}", total_summary.p95_ms);
    println!("p99_ms: {:.2}", total_summary.p99_ms);
    println!("max_ms: {:.2}", total_summary.max_ms);
    println!("warm_avg_ms: {:.2}", warm_summary.avg_ms);
    println!("warm_p95_ms: {:.2}", warm_summary.p95_ms);
    println!("warm_p99_ms: {:.2}", warm_summary.p99_ms);
    println!("fps: {:.1}", fps);
    if profile_side_panel {
        let markdown_frames = side_panel_profiles
            .iter()
            .filter(|frame| frame.markdown_renders > 0)
            .count();
        let mermaid_miss_frames = side_panel_profiles
            .iter()
            .filter(|frame| frame.mermaid_cache_misses > 0)
            .count();
        let render_miss_frames = side_panel_profiles
            .iter()
            .filter(|frame| frame.side_panel_render_misses > 0)
            .count();
        println!("cold_frames: {}", cold_frame_count);
        println!("frames_with_markdown_render: {}", markdown_frames);
        println!("frames_with_mermaid_cache_miss: {}", mermaid_miss_frames);
        println!("frames_with_render_cache_miss: {}", render_miss_frames);
        if let Some(stats) = side_panel_final_stats {
            println!(
                "side_panel_markdown_cache_hits: {}",
                stats.markdown_cache_hits
            );
            println!(
                "side_panel_markdown_cache_misses: {}",
                stats.markdown_cache_misses
            );
            println!("side_panel_render_cache_hits: {}", stats.render_cache_hits);
            println!(
                "side_panel_render_cache_misses: {}",
                stats.render_cache_misses
            );
            println!(
                "side_panel_markdown_cache_entries: {}",
                stats.markdown_cache_entries
            );
            println!(
                "side_panel_render_cache_entries: {}",
                stats.render_cache_entries
            );
        }
        if let Some(stats) = markdown_final_stats {
            println!("markdown_total_renders: {}", stats.total_renders);
        }
        if let Some(stats) = mermaid_final_stats {
            println!("mermaid_total_requests: {}", stats.total_requests);
            println!("mermaid_cache_hits: {}", stats.cache_hits);
            println!("mermaid_cache_misses: {}", stats.cache_misses);
            println!("mermaid_render_success: {}", stats.render_success);
            println!("mermaid_deferred_enqueued: {}", stats.deferred_enqueued);
            println!("mermaid_deferred_deduped: {}", stats.deferred_deduped);
            println!(
                "mermaid_deferred_worker_renders: {}",
                stats.deferred_worker_renders
            );
            println!("mermaid_image_state_hits: {}", stats.image_state_hits);
            println!("mermaid_image_state_misses: {}", stats.image_state_misses);
            println!(
                "mermaid_fit_protocol_rebuilds: {}",
                stats.fit_protocol_rebuilds
            );
            println!(
                "mermaid_viewport_protocol_rebuilds: {}",
                stats.viewport_protocol_rebuilds
            );
        }
        if let Some(summary) = mermaid_ui_summary {
            println!("mermaid_pending_frames: {}", summary.pending_frames);
            println!(
                "mermaid_protocol_render_frames: {}",
                summary.protocol_render_frames
            );
            println!(
                "mermaid_protocol_rebuild_frames: {}",
                summary.protocol_rebuild_frames
            );
            if let Some(frame) = summary.first_worker_render_frame {
                println!("mermaid_first_worker_render_frame: {}", frame);
            }
            if let Some(ms) = summary.time_to_first_worker_render_ms {
                println!("mermaid_time_to_first_worker_render_ms: {:.2}", ms);
            }
            if let Some(frame) = summary.first_protocol_render_frame {
                println!("mermaid_first_protocol_render_frame: {}", frame);
            }
            if let Some(ms) = summary.time_to_first_protocol_render_ms {
                println!("mermaid_time_to_first_protocol_render_ms: {:.2}", ms);
            }
            if let Some(frame) = summary.first_deferred_idle_frame {
                println!("mermaid_first_deferred_idle_frame: {}", frame);
            }
            if let Some(ms) = summary.time_to_deferred_idle_ms {
                println!("mermaid_time_to_deferred_idle_ms: {:.2}", ms);
            }
        }
    }

    Ok(())
}
