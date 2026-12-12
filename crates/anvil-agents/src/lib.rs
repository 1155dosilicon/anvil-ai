//! AI agent integration for Anvil.
//!
//! * [`skills`] – canonical skills embedded in the binary and their
//!   folder (`<name>/SKILL.md`) rendering.
//! * [`config`] – surgical JSON / TOML edits of MCP configuration files.
//! * [`agents`] – adapters for Claude, Codex, Antigravity, Cursor,
//!   VS Code / GitHub Copilot, Gemini CLI, Windsurf, OpenCode and Kiro CLI:
//!   detection, idempotent setup with backups and atomic writes, removal.
//! * [`paths`] – where agent files live (real user or [`anvil_core::EnvMode::Sandbox`]).
//! * [`templates`] – files for the root of the USB drive.

pub mod agents;
pub mod config;
pub mod error;
pub mod fsutil;
pub mod paths;
pub mod skills;
pub mod templates;

pub use agents::{
    detect_agent, detect_all, install_canonical_skills, is_anvil_command, is_known_agent, parse_agent_list,
    remove_agent, setup_agent, Action, AgentContext, AgentId, AgentReport, AgentStatus, RemoveOptions, Selection,
    SetupOptions,
};
pub use config::{generic_snippet, generic_snippet_with_layout, ConfigFormat, JsonLayout, McpEntry};
pub use error::{AgentError, Result};
pub use paths::AgentPaths;
pub use skills::{embedded, embedded_skill, Skill, SkillLayout};
