//! Kodama: context-graph agent harness driven by Echo over ACP.

pub mod acp;
pub mod agent;
pub mod budget;
pub mod echo;
pub mod prompt;
pub mod together;

/// The package version shared by the library and command-line binary.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
