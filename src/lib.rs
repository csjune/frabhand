//! Shared runtime for the CLI, editor adapter, and terminal.
//! Front ends translate input and events; this crate owns provider calls, transcripts, and workspace operations.

pub mod agent;
pub mod attachments;
pub mod auth;
pub mod commands;
pub mod config;
pub mod connections;
pub mod context;
pub mod copilot;
pub mod freehand;
mod hooks;
pub use hooks::StatusCommand;
pub mod image_blobs;
pub mod instructions;
pub mod mcp;
pub mod models;
pub mod platform;
mod progress;
pub mod provider;
pub mod services;
pub mod session;
pub mod shell;
pub mod suggestion;
mod tool;
pub mod usage;
pub mod vertex;
pub mod wire;
