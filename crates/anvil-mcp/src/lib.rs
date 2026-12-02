//! Unified stdio MCP server for Anvil.

pub mod diag;
pub mod filelock;
pub mod pe;
pub mod protocol;
pub mod toolchain;
pub mod tools;

use std::io::{self, BufReader};
use std::path::PathBuf;

use anvil_core::{EnvMode, InstallLayout};

pub use protocol::{handle_line, serve_stdio};
pub use tools::{ToolCallOutcome, ToolRegistry};

/// Run the MCP server on process stdin/stdout until EOF, then cleanly shut down all LSP servers.
pub fn run_stdio_server(layout: InstallLayout, default_workspace: PathBuf, env_mode: EnvMode) -> io::Result<()> {
    let registry = ToolRegistry::new(layout, default_workspace, env_mode);
    // `Stdin`/`Stdout` (not their locks) are `Send`: the reader runs on its own thread.
    let mut reader = BufReader::new(io::stdin());
    let mut writer = io::stdout();
    let result = serve_stdio(&mut reader, &mut writer, &registry);
    registry.shutdown();
    result
}
