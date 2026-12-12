use std::path::PathBuf;

use anvil_core::CoreError;

#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    #[error(transparent)]
    Core(#[from] CoreError),

    /// An existing configuration file could not be parsed. It is never modified.
    #[error("cannot parse {format} in '{}': {message} (the file was left untouched; {hint})", path.display())]
    InvalidConfig {
        path: PathBuf,
        format: &'static str,
        message: String,
        /// What the user can do about it.
        hint: &'static str,
    },

    /// The file is not UTF-8 text (e.g. ANSI or UTF-16). It is never modified.
    #[error("'{}' is not UTF-8 text ({detail}; the file was left untouched; save it as UTF-8 and retry)", path.display())]
    NotUtf8 { path: PathBuf, detail: &'static str },

    /// The file parses but has an unexpected shape (e.g. `mcpServers` is not an object).
    #[error("unexpected structure in '{}': {message} (the file was left untouched)", path.display())]
    UnexpectedStructure { path: PathBuf, message: String },

    /// The config already has an `anvil` server that does not run anvil (a user's own server).
    #[error("'{}' already has an MCP server named `anvil` that does not run anvil (command '{command}'); it was left untouched (rename or remove that server, then retry)", path.display())]
    ForeignEntry { path: PathBuf, command: String },

    #[error("unknown agent '{0}' (known agents: claude, codex, antigravity, cursor, vscode, gemini-cli, windsurf, opencode, kiro-cli)")]
    UnknownAgent(String),

    /// `--only` was given, but only empty names (`--only ""`, `--only ,`).
    #[error("--only names no agent (known agents: claude, codex, antigravity, cursor, vscode, gemini-cli, windsurf, opencode, kiro-cli)")]
    EmptyAgentList,

    #[error("unknown skill '{0}' (run `anvil skills list`)")]
    UnknownSkill(String),

    #[error("invalid skill file '{name}': {message}")]
    InvalidSkill { name: String, message: String },

    #[error("cannot determine {0}")]
    Environment(String),
}

pub type Result<T, E = AgentError> = std::result::Result<T, E>;
