//! Where agent configuration lives, for the real user or for a sandbox.

use std::path::{Path, PathBuf};

use anvil_core::EnvMode;

use crate::error::{AgentError, Result};

/// User directories relevant to agent configuration.
///
/// In [`EnvMode::Sandbox`] every path is below the sandbox directory and
/// override variables (`SILICONFLOWER_DATA_DIR`, `CODEX_HOME`, `APPDATA`)
/// are ignored, so a sandbox can never leak into the real user profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentPaths {
    /// `%USERPROFILE%`.
    pub home: PathBuf,
    /// `%APPDATA%` (`%USERPROFILE%\AppData\Roaming`).
    pub appdata: PathBuf,
    /// `$SILICONFLOWER_DATA_DIR` override.
    pub siliconflower_data_dir: Option<PathBuf>,
    /// `$CODEX_HOME` override.
    pub codex_home: Option<PathBuf>,
    /// `$COPILOT_HOME` override.
    pub copilot_home: Option<PathBuf>,
    /// `$XDG_CONFIG_HOME` override (OpenCode).
    pub xdg_config_home: Option<PathBuf>,
}

fn env_dir(key: &str) -> Option<PathBuf> {
    std::env::var_os(key)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

impl AgentPaths {
    pub fn from_mode(mode: &EnvMode) -> Result<Self> {
        match mode {
            EnvMode::Sandbox(root) => Ok(Self::sandbox(root)),
            EnvMode::Real => Self::real(),
        }
    }

    /// Fake home at `<root>/home` (same layout as `anvil-env`'s sandbox).
    pub fn sandbox(root: &Path) -> Self {
        let home = root.join("home");
        Self {
            appdata: home.join("AppData").join("Roaming"),
            siliconflower_data_dir: None,
            codex_home: None,
            copilot_home: None,
            xdg_config_home: None,
            home,
        }
    }

    pub fn real() -> Result<Self> {
        let home = env_dir("USERPROFILE")
            .or_else(|| env_dir("HOME"))
            .ok_or_else(|| AgentError::Environment("the user home directory (%USERPROFILE%)".into()))?;
        let appdata = env_dir("APPDATA").unwrap_or_else(|| home.join("AppData").join("Roaming"));
        Ok(Self {
            appdata,
            siliconflower_data_dir: env_dir("SILICONFLOWER_DATA_DIR"),
            codex_home: env_dir("CODEX_HOME"),
            copilot_home: env_dir("COPILOT_HOME"),
            xdg_config_home: env_dir("XDG_CONFIG_HOME"),
            home,
        })
    }

    pub fn siliconflower_dir(&self) -> PathBuf {
        self.siliconflower_data_dir
            .clone()
            .unwrap_or_else(|| self.home.join(".siliconflower"))
    }

    pub fn claude_cli_config(&self) -> PathBuf {
        self.home.join(".claude.json")
    }

    pub fn claude_dir(&self) -> PathBuf {
        self.home.join(".claude")
    }

    /// `%APPDATA%\Claude`.
    pub fn claude_desktop_dir(&self) -> PathBuf {
        self.appdata.join("Claude")
    }

    pub fn codex_dir(&self) -> PathBuf {
        self.codex_home.clone().unwrap_or_else(|| self.home.join(".codex"))
    }

    /// `~/.agents` (shared skills directory read by Codex).
    pub fn shared_agents_dir(&self) -> PathBuf {
        self.home.join(".agents")
    }

    pub fn antigravity_dir(&self) -> PathBuf {
        self.home.join(".gemini").join("antigravity")
    }

    /// `~/.gemini/config` (official Antigravity global customization discovery root).
    pub fn gemini_config_dir(&self) -> PathBuf {
        self.home.join(".gemini").join("config")
    }

    /// `~/.gemini` (Gemini CLI global config/skills root).
    pub fn gemini_cli_dir(&self) -> PathBuf {
        self.home.join(".gemini")
    }

    /// `~/.cursor` (Cursor global MCP and skills root).
    pub fn cursor_dir(&self) -> PathBuf {
        self.home.join(".cursor")
    }

    /// `%APPDATA%\Code\User` (VS Code user configuration directory).
    pub fn vscode_user_dir(&self) -> PathBuf {
        self.appdata.join("Code").join("User")
    }

    /// `~/.copilot` (GitHub Copilot CLI config and global skills root; `$COPILOT_HOME` overrides).
    pub fn copilot_dir(&self) -> PathBuf {
        self.copilot_home.clone().unwrap_or_else(|| self.home.join(".copilot"))
    }

    /// `~/.codeium/windsurf` (Windsurf global MCP and skills root).
    pub fn windsurf_dir(&self) -> PathBuf {
        self.home.join(".codeium").join("windsurf")
    }

    /// `~/.config/opencode` (OpenCode global config and skills root; `$XDG_CONFIG_HOME` overrides).
    pub fn opencode_dir(&self) -> PathBuf {
        self.xdg_config_home
            .clone()
            .unwrap_or_else(|| self.home.join(".config"))
            .join("opencode")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sandbox_paths_stay_inside_the_sandbox() {
        let root = Path::new("/sandbox");
        let p = AgentPaths::from_mode(&EnvMode::Sandbox(root.into())).unwrap();
        for path in [
            p.siliconflower_dir(),
            p.claude_cli_config(),
            p.claude_desktop_dir(),
            p.codex_dir(),
            p.antigravity_dir(),
            p.shared_agents_dir(),
            p.gemini_cli_dir(),
            p.cursor_dir(),
            p.vscode_user_dir(),
            p.copilot_dir(),
            p.windsurf_dir(),
            p.opencode_dir(),
        ] {
            assert!(path.starts_with(root), "{}", path.display());
        }
        assert_eq!(p.siliconflower_dir(), root.join("home").join(".siliconflower"));
    }

    #[test]
    fn overrides() {
        let mut p = AgentPaths::sandbox(Path::new("/s"));
        p.siliconflower_data_dir = Some("/data/sf".into());
        p.codex_home = Some("/data/codex".into());
        assert_eq!(p.siliconflower_dir(), PathBuf::from("/data/sf"));
        assert_eq!(p.codex_dir(), PathBuf::from("/data/codex"));
    }
}
