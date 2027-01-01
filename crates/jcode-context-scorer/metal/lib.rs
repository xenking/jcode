#![forbid(unsafe_code)]
//! Cargo features are additive across targets. Activate Candle Metal through
//! this macOS-only dependency so CPU builds can use the same scorer source.
//! candle-nn/metal also enables the matching backend in candle-core.
#[cfg(all(target_os = "macos", feature = "metal"))]
pub use candle_nn as nn;
