pub mod agent;
pub mod auth;
pub mod config;
pub mod connections;
pub mod modelmetadata;
pub mod mcp;
pub mod pricing;
pub mod provider;
pub mod session;
pub mod snapshots;
pub mod style;
pub mod tools;
pub mod tui;
pub mod util;
pub mod workbench;
pub mod ui;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const PROMPT: &str = include_str!("../prompt.md");
