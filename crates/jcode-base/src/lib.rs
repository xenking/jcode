//! `jcode-base`: foundational layer of the jcode application core.
//!
//! This crate holds the downward-closed set of modules that the upper
//! server/tool/agent layer (`jcode-app-core`) depends on: provider, auth,
//! config, session, message, memory, telemetry, and their supporting leaves.
//! Splitting it out lets the two halves compile as separate rustc units so the
//! largest compilation unit (and its peak memory) is roughly halved.
//!
//! `jcode-app-core` re-exports this crate via `pub use jcode_base::*`, so every
//! existing `crate::<module>` path in the upper layers keeps resolving.
// Tests hold the std env/home serialization lock across awaits on purpose.
#![cfg_attr(test, allow(clippy::await_holding_lock))]
#![allow(
    unknown_lints,
    clippy::collapsible_match,
    clippy::manual_checked_ops,
    clippy::unnecessary_sort_by,
    clippy::useless_conversion
)]

pub mod account_login;
pub mod agent_profile;
pub mod applets;
pub mod auth;
pub mod background;
pub mod browser;
pub mod browser_detect;
pub mod bus;
pub mod cache_invalidation;
pub mod cache_tracker;
pub mod catalog_generation;
pub mod claude_live;
pub mod client_focus;
pub mod client_input;
mod client_surface;
pub mod cloud_environment;
pub mod compaction;
pub mod companion_client;
pub mod config;
pub mod console;
pub mod context_limits;
pub mod copilot_usage;
pub mod desktop_state;
pub mod detected_emails;
pub mod egress;
#[cfg(feature = "embeddings")]
pub mod embedding;
pub mod embedding_backend;
#[cfg(not(feature = "embeddings"))]
pub mod embedding_stub;
pub mod env;
pub mod local_usage;
pub use jcode_core::sys;
pub mod external_auth;
pub mod gateway;
pub mod generated_image;
pub mod git_inspection;
pub mod github;
pub mod gmail;
pub mod goal;
pub mod google_calendar;
pub mod harness_detect;
pub mod home_path;
pub mod hooks;
pub mod id;
pub mod image_normalize;
pub mod import;
pub mod inherited_children;
pub mod jev;
pub mod kv_cache_monitor;
pub mod live_tests;
pub mod logging;
pub mod mcp;
pub mod memory;
pub mod memory_agent;
pub mod memory_graph;
pub mod memory_jev;
pub mod memory_judge_metrics;
pub mod memory_log;
pub mod memory_rerank;
mod memory_rerank_backoff;
pub mod memory_types;
pub mod message;
pub mod mobile_runner;
pub mod mobile_sync;
pub mod model_pricing;
pub mod model_prompt;
pub mod model_usage;
pub mod output_style;
pub mod persistence_batch;
pub mod worker_budget;

/// Enable write batching for the daemon-owned stores.
pub fn start_daemon_writeback() -> persistence_batch::DaemonWrites {
    persistence_batch::start_daemon(|| {
        provider_activity_oauth::flush_oauth_usage();
        session_telemetry::flush_pending();
        kv_cache_monitor::flush_checkpoints();
    })
}
pub mod plan;
pub mod platform;
pub mod power_inhibit;
pub mod process_memory;
pub mod process_title;
pub mod prompt;
pub mod protocol;
pub mod provider;
pub mod provider_activity;
pub mod provider_activity_oauth;
pub mod provider_catalog;
pub mod recent_session_index;
pub mod registry;
pub mod request_usage;
pub mod routing_accounts;
pub mod routing_availability;
pub mod routing_meters;
pub mod routing_service;
pub mod routing_state;
pub mod routing_view;
pub mod runtime_activity;
pub mod runtime_memory_log;
pub mod safety;
pub mod scratch_maintenance;
pub mod session;
pub mod session_list_cache;
pub mod session_metrics;
mod session_persisted;
pub mod session_telemetry;
pub mod session_title;
pub mod side_panel;
pub mod sidecar;
pub mod skill;
pub mod soft_interrupt_store;
pub mod stdin_detect;
pub mod storage;
pub mod subscription_api;
pub mod subscription_catalog;
pub mod subscription_notice;
pub mod swarm_traffic;
pub mod telegram;
pub mod telemetry {
    pub use jcode_telemetry_core::*;
}
pub mod terminal_launch;
pub mod todo;
pub mod transcript_sample;
pub mod transport;
pub mod usage;
pub mod util;
pub mod voice_intent;
#[cfg(not(feature = "embeddings"))]
pub use embedding_stub as embedding;
pub use jcode_core::{terminal_eprint, terminal_eprintln, terminal_print, terminal_println};
