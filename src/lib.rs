//! Kodama: context-graph agent harness driven by Echo over ACP.

pub mod acp;
pub mod agent;
/// A registered agent's shared event stream, also written by Kota's web UI.
pub mod agent_log;
pub mod budget;
pub mod context;
pub mod echo;
pub mod fading;
mod frontmatter;
pub mod jobs;
pub mod mailbox;
pub mod mcp;
/// Kota's isolated worker, which reaches the world only through its parent.
pub mod nexus;
/// A person's rules for outside actions.
pub mod policy;
pub mod prompt;
/// Records visible ACP turns in a per-agent Markdown log.
pub mod stream;
pub mod together;
pub mod tools;

/// The package version shared by the library and command-line binary.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
