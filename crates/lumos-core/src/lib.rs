#![forbid(unsafe_code)]

//! Pure, platform-agnostic core engine for Lumos.
//!
//! This crate has zero Windows, GPUI, or OS-specific dependencies and uses
//! explicitly injected timestamps (`DateTime<Utc>` / `Duration`) so all color,
//! solar, scheduling, state machine, configuration, and IPC logic can be tested
//! deterministically.

pub mod als;
pub mod color;
pub mod color_backend;
pub mod config;
pub mod config_intent;
pub mod config_path;
pub mod coordinates;
pub mod ipc;
pub mod mapping;
pub mod osd;
pub mod schedule;
pub mod smart_lighting;
pub mod solar;
pub mod state;
